//! S6 op S slots (B4): `pool-<n>/` worktrees with `slot.git` alternates onto the mirror.
//!
//! Layout: `<pool_root>/pool-<n>/{slot.git, tree}` (one root per `(repo_id, trust_profile)`, from
//! `LaneLayout::pool_root`) plus the durable claim `pool-<n>.owner` and
//! its `pool-<n>.lock` beside (not inside) the slot, so code running in the slot can never forge or drop a claim.
//! Every host-side write goes through the pool root's fd with `O_NOFOLLOW`, and each claim rebuilds its slot from scratch.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::git::{ContainedGit, GitSandbox, fs_at, index};
use super::lane_process::{CgroupRoot, RunCgroup};
use super::{ProcIdentity, ProcState};
use crate::error::DaemonError;

pub const MAX_SLOTS: u32 = 64;
const DAEMON_INDEX: &str = "daemon.index";
const DAEMON_INDEX_LOCK: &str = "daemon.index.lock";
const MAX_LANE_INDEX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    pub index: u32,
    pub path: PathBuf,
    pub slot_git: PathBuf,
    pub tree: PathBuf,
    pub dispatch_id: String,
    /// Unique per claim, so a handle from an earlier claim of the same slot never matches the marker.
    pub claim: String,
}

impl Slot {
    /// The only lane run id this claim accepts an exit proof for; derived from the claim, so it is never reused.
    pub fn run_id(&self) -> &str {
        &self.claim
    }
}

/// What a lane needs bound to commit in its slot: `slot.git` writable, the mirror's objects read-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneGitMounts {
    pub rw: Vec<PathBuf>,
    pub ro: Vec<PathBuf>,
}

#[derive(Clone)]
pub struct WorktreePool {
    pub root: PathBuf,
    pub mirror: PathBuf,
    pub capacity: u32,
    sandbox: GitSandbox,
    ro_dir: PathBuf,
    root_fd: Arc<fs_at::DirHandle>,
}

/// The `pool-<n>.owner` marker: `<claim> <dispatch_id>\n`, then `<run_id>\n` once the lane run is bound.
struct Claim {
    token: String,
    dispatch_id: String,
    run_id: Option<String>,
}

impl Claim {
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let (token, dispatch_id) = lines.next()?.split_once(' ')?;
        let run_id = lines.next();
        let valid = valid_id(token) && valid_id(dispatch_id) && run_id.is_none_or(valid_id);
        if !valid || lines.next().is_some() {
            return None;
        }
        Some(Self {
            token: token.to_owned(),
            dispatch_id: dispatch_id.to_owned(),
            run_id: run_id.map(str::to_owned),
        })
    }
}

fn containment(message: impl Into<String>) -> DaemonError {
    DaemonError::Containment(message.into())
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn slot_name(index: u32) -> String {
    format!("pool-{index}")
}

fn owner_name(index: u32) -> String {
    format!("pool-{index}.owner")
}

fn os_str_bytes(value: &std::ffi::OsStr) -> Result<&[u8], DaemonError> {
    #[cfg(unix)]
    {
        Ok(std::os::unix::ffi::OsStrExt::as_bytes(value))
    }
    #[cfg(not(unix))]
    {
        value.to_str().map(str::as_bytes).ok_or_else(|| {
            DaemonError::Unsupported(
                "non-UTF-8 worktree paths are unsupported on this platform".into(),
            )
        })
    }
}

/// Drops the slot tree (its `slot.git` included) and then the claim, in that order.
fn unclaim(root: &fs_at::DirHandle, index: u32) -> Result<(), DaemonError> {
    fs_at::remove(root, slot_name(index))?;
    fs_at::remove(root, owner_name(index))?;
    Ok(())
}

impl WorktreePool {
    /// `pool_root` is the final per-`(repo_id, trust_profile)` directory (`LaneLayout::pool_root`), used as is;
    /// its last component must be a plain directory, never a symlink.
    #[cfg(not(unix))]
    pub fn open(
        _sandbox: &GitSandbox,
        _pool_root: &Path,
        _mirror: &Path,
        _ro_dir: &Path,
        _capacity: u32,
    ) -> Result<Self, DaemonError> {
        Err(DaemonError::Unsupported(
            "worktree pool requires Unix O_NOFOLLOW filesystem support".into(),
        ))
    }

    /// `pool_root` is the final per-`(repo_id, trust_profile)` directory (`LaneLayout::pool_root`), used as is;
    /// its last component must be a plain directory, never a symlink.
    #[cfg(unix)]
    pub fn open(
        sandbox: &GitSandbox,
        pool_root: &Path,
        mirror: &Path,
        ro_dir: &Path,
        capacity: u32,
    ) -> Result<Self, DaemonError> {
        if capacity == 0 || capacity > MAX_SLOTS {
            return Err(containment(format!(
                "pool capacity must be 1..={MAX_SLOTS}"
            )));
        }
        let (Some(parent), Some(name)) = (pool_root.parent(), pool_root.file_name()) else {
            return Err(containment("pool root needs a parent directory"));
        };
        std::fs::create_dir_all(parent)?;
        let root_fd = fs_at::ensure_dir(fs_at::anchor(parent)?, Path::new(name))
            .map_err(|error| containment(format!("pool root is not a plain directory: {error}")))?;
        Ok(Self {
            root: std::fs::canonicalize(parent)?.join(name),
            mirror: mirror.to_path_buf(),
            capacity,
            sandbox: sandbox.clone(),
            ro_dir: ro_dir.to_path_buf(),
            root_fd: Arc::new(root_fd),
        })
    }

    /// The run prefix of every git run this claim spawns; `LaneLauncher::reap_prefix` takes it.
    pub fn claim_prefix(slot: &Slot) -> &str {
        &slot.claim
    }

    #[doc(hidden)]
    pub fn git(&self, slot: &Slot) -> ContainedGit {
        let sandbox = self
            .sandbox
            .clone()
            .with_run_prefix(Self::claim_prefix(slot));
        ContainedGit::private(&sandbox, &slot.slot_git, &slot.path, &self.ro_dir)
            .with_work_tree(&slot.tree)
            .with_alternates([self.mirror_objects()])
    }

    fn mirror_objects(&self) -> PathBuf {
        self.mirror.join("objects")
    }

    /// Binds for the lane sandbox; bwrap binds at identical paths, so `tree/.git`'s absolute gitdir resolves inside it.
    pub fn lane_git_mounts(&self, slot: &Slot) -> LaneGitMounts {
        LaneGitMounts {
            rw: vec![slot.slot_git.clone()],
            ro: vec![self.mirror_objects()],
        }
    }

    /// Discards every piece of git metadata the lane could have written; run before any daemon-side git on the slot.
    pub fn reseal(&self, slot: &Slot) -> Result<(), DaemonError> {
        if slot.path != self.root.join(slot_name(slot.index)) {
            return Err(containment("slot is not from this pool"));
        }
        self.git(slot).reseal()
    }

    /// Claims a free slot (`O_EXCL` on its owner marker), rebuilds it, then checks out `staging_sha` into a clean tree.
    pub async fn acquire(&self, dispatch_id: &str, staging_sha: &str) -> Result<Slot, DaemonError> {
        if !valid_id(dispatch_id) {
            return Err(containment("invalid dispatch id"));
        }
        if staging_sha.len() != 40 || !staging_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(containment("staging sha must be a full object id"));
        }
        let claim = uuid::Uuid::now_v7().simple().to_string();
        let index = self.claim(&claim, dispatch_id)?;
        let path = self.root.join(slot_name(index));
        let slot = Slot {
            index,
            slot_git: path.join("slot.git"),
            tree: path.join("tree"),
            path,
            dispatch_id: dispatch_id.to_owned(),
            claim,
        };
        let gitfile = [b"gitdir: ", os_str_bytes(slot.slot_git.as_os_str())?, b"\n"].concat();
        let prepared = match self
            .with_claim(&slot, move |root, _| rebuild(root, index, &gitfile))
            .await
        {
            Ok(()) => self.checkout(&slot, staging_sha).await,
            Err(error) => Err(error),
        };
        if let Err(error) = prepared {
            if let Err(cleanup) = self
                .with_claim(&slot, move |root, _| unclaim(root, index))
                .await
            {
                tracing::warn!(slot = index, %cleanup, "failed acquire left its slot claimed");
            }
            return Err(error);
        }
        Ok(slot)
    }

    fn claim(&self, token: &str, dispatch_id: &str) -> Result<u32, DaemonError> {
        let record = format!("{token} {dispatch_id}\n");
        for index in 0..self.capacity {
            match fs_at::create_new(&*self.root_fd, owner_name(index), record.as_bytes()) {
                Ok(()) => return Ok(index),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(containment(format!(
            "all {} slots are in use",
            self.capacity
        )))
    }

    /// Every claim in this pool, bound or not, for boot recovery of claims no row names.
    pub async fn claims(&self) -> Result<Vec<PoolClaim>, DaemonError> {
        let (root, root_fd) = (self.root.clone(), self.root_fd.clone());
        tokio::task::spawn_blocking(move || {
            let mut claims = Vec::new();
            for index in owner_indices(&root)? {
                let _lock = fs_at::lock(&*root_fd, format!("pool-{index}.lock"))?;
                let text = match fs_at::read_to_string(&*root_fd, owner_name(index)) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    text => text?,
                };
                let Some(claim) = Claim::parse(&text) else {
                    tracing::warn!(slot = index, pool = %root.display(), "unreadable slot claim left in place");
                    continue;
                };
                let path = root.join(slot_name(index));
                claims.push(PoolClaim {
                    bound: claim.run_id.is_some(),
                    slot: Slot {
                        index,
                        slot_git: path.join("slot.git"),
                        tree: path.join("tree"),
                        path,
                        dispatch_id: claim.dispatch_id,
                        claim: claim.token,
                    },
                });
            }
            Ok(claims)
        })
        .await
        .map_err(|error| containment(format!("claim scan task failed: {error}")))?
    }

    /// Every claim marker under `<work_root>/pools/*/*`, read without opening a pool (G4 cutover).
    pub fn claims_at(work_root: &Path) -> std::io::Result<Vec<PathBuf>> {
        std::fs::metadata(work_root)?;
        let mut owners = Vec::new();
        for repo in subdirs(&work_root.join("pools"))? {
            for pool in subdirs(&repo)? {
                for entry in std::fs::read_dir(&pool)? {
                    let entry = entry?;
                    let name = entry.file_name();
                    let marker = name
                        .to_str()
                        .is_some_and(|name| name.starts_with("pool-") && name.ends_with(".owner"));
                    if marker {
                        owners.push(entry.path());
                    }
                }
            }
        }
        Ok(owners)
    }

    /// Runs `f` under the slot's `flock` with the durable claim, or `None` once `slot` no longer holds it.
    async fn with_slot_lock<T: Send + 'static>(
        &self,
        slot: &Slot,
        f: impl FnOnce(&fs_at::DirHandle, Option<Claim>) -> Result<T, DaemonError> + Send + 'static,
    ) -> Result<T, DaemonError> {
        if slot.path != self.root.join(slot_name(slot.index)) {
            return Err(containment("slot is not from this pool"));
        }
        let root = self.root_fd.clone();
        let (index, token, dispatch_id) =
            (slot.index, slot.claim.clone(), slot.dispatch_id.clone());
        tokio::task::spawn_blocking(move || {
            let _lock = fs_at::lock(&*root, format!("pool-{index}.lock"))?;
            let claim = fs_at::read_to_string(&*root, owner_name(index))
                .ok()
                .and_then(|text| Claim::parse(&text))
                .filter(|claim| claim.token == token && claim.dispatch_id == dispatch_id);
            f(&root, claim)
        })
        .await
        .map_err(|error| containment(format!("slot lock task failed: {error}")))?
    }

    /// Runs `f` under the slot's `flock`, only while `slot` still holds the durable claim.
    async fn with_claim<T: Send + 'static>(
        &self,
        slot: &Slot,
        f: impl FnOnce(&fs_at::DirHandle, Claim) -> Result<T, DaemonError> + Send + 'static,
    ) -> Result<T, DaemonError> {
        self.with_slot_lock(slot, move |root, claim| match claim {
            Some(claim) => f(root, claim),
            None => Err(containment("slot is not owned by this claim")),
        })
        .await
    }

    async fn checkout(&self, slot: &Slot, sha: &str) -> Result<(), DaemonError> {
        let git = self.git(slot);
        git.init()?;
        git.run(&["update-ref", "--no-deref", "HEAD", sha])
            .await?
            .ok("detach HEAD")?;
        git.run(&["read-tree", "--reset", "-u", sha])
            .await?
            .ok("read-tree")?;
        git.run(&["clean", "-ffdxq"]).await?.ok("clean")?;
        let status = git
            .run(&[
                "status",
                "--porcelain=v2",
                "-z",
                "--untracked-files=all",
                "--ignored",
            ])
            .await?
            .ok("status")?;
        if !status.stdout.is_empty() {
            return Err(containment("slot tree is not clean after checkout"));
        }
        Ok(())
    }

    /// `status --porcelain=v2 -z --untracked-files=all` of the slot, for the return-bundle decision, plus a record per
    /// path the lane's own index stages differently from HEAD.
    /// The lane writes `slot.git/index` (assume-unchanged, skip-worktree, forged stat data all hide edits), so the
    /// tree is compared against an index rebuilt from HEAD outside every lane mount; the lane's index is never handed
    /// to git, only its verified entries are compared with HEAD's. A corrupt, split or unreadable index is an error.
    pub async fn status(&self, slot: &Slot) -> Result<Vec<u8>, DaemonError> {
        let anchor = fs_at::anchor(&slot.path)?;
        for name in [DAEMON_INDEX, DAEMON_INDEX_LOCK] {
            fs_at::remove(&anchor, name)?;
        }
        let git = self
            .git(slot)
            .with_index_file(&slot.path.join(DAEMON_INDEX));
        git.run(&["read-tree", "HEAD"]).await?.ok("read-tree")?;
        let mut status = git
            .run(&["status", "--porcelain=v2", "-z", "--untracked-files=all"])
            .await?
            .ok("status")?
            .stdout;
        let shown = porcelain_paths(&status);
        for record in self.staged(slot, &anchor).await? {
            if !shown.contains(&record.path) {
                status.extend_from_slice(&record.porcelain);
            }
        }
        Ok(status)
    }

    /// Every entry of the lane's index (read and checksummed off the async workers) that differs from HEAD's tree.
    async fn staged(
        &self,
        slot: &Slot,
        anchor: &fs_at::DirHandle,
    ) -> Result<Vec<StagedRecord>, DaemonError> {
        let git_dir = fs_at::open_dir(anchor, Path::new("slot.git"))?;
        let entries = tokio::task::spawn_blocking(move || {
            index::read(
                &git_dir,
                "index",
                MAX_LANE_INDEX_BYTES,
                index::MAX_DECODED_BYTES,
            )
        })
        .await
        .map_err(|error| containment(format!("lane index reader failed: {error}")))?
        .map_err(|error| containment(format!("the lane's index is refused: {error}")))?;
        let head = self
            .git(slot)
            .run(&["ls-tree", "-r", "-z", "--full-tree", "HEAD"])
            .await?
            .ok("ls-tree")?
            .stdout;
        Ok(staged_records(tree_entries(&head)?, entries))
    }

    /// Records that this claim's lane run (`slot.run_id()`) is about to start and returns the id to launch it under;
    /// `release` then accepts only that run's exit proof.
    pub async fn bind_run(&self, slot: &Slot) -> Result<String, DaemonError> {
        let (owner, run_id) = (owner_name(slot.index), slot.run_id().to_owned());
        let (line, index) = (format!("{run_id}\n"), slot.index);
        self.with_claim(slot, move |root, claim| {
            if claim.run_id.is_some() {
                return Err(containment("slot already has a bound run"));
            }
            // Nothing has launched yet, so a failed bind frees the claim rather than stranding it unbound.
            fs_at::append(root, owner, line.as_bytes()).map_err(|error| {
                if let Err(cleanup) = unclaim(root, index) {
                    tracing::warn!(slot = index, %cleanup, "failed bind left its slot claimed");
                }
                DaemonError::from(error)
            })
        })
        .await?;
        Ok(run_id)
    }

    /// Frees a claim whose run was never bound (the lane is abandoned before launch); a bound claim needs `release`.
    pub async fn release_unbound(&self, slot: Slot) -> Result<(), DaemonError> {
        let index = slot.index;
        self.with_claim(&slot, move |root, claim| {
            if claim.run_id.is_some() {
                return Err(containment(
                    "slot has a bound run; release it with its exit proof",
                ));
            }
            unclaim(root, index)
        })
        .await
    }

    /// Boot recovery for a crash between `bind_run` and the launcher's `spawning` record: the claim is
    /// bound but nothing was ever exec'd. Released only when its run cgroup is absent or empty.
    pub async fn release_stranded(&self, slot: Slot) -> Result<(), DaemonError> {
        let cgroup = CgroupRoot::get()?
            .runs
            .join(format!("run-{}", slot.run_id()));
        if cgroup.exists() && RunCgroup::at(&cgroup)?.populated()? {
            return Err(containment(
                "the stranded claim's run cgroup still holds processes",
            ));
        }
        let index = slot.index;
        self.with_claim(&slot, move |root, claim| {
            if claim.run_id.as_deref() != Some(claim.token.as_str()) {
                return Err(containment("slot is not bound to its own claim"));
            }
            unclaim(root, index)
        })
        .await
    }

    /// GC after the exit proof of this claim's bound run, under one lock; a claim already gone succeeds untouched.
    pub async fn release(&self, slot: Slot, proof: &ProcIdentity) -> Result<(), DaemonError> {
        if proof.state != ProcState::Exited || proof.exited_at_ms.is_none() {
            return Err(containment("slot release needs the run's exit proof"));
        }
        let bound = format!("run-{}", slot.run_id());
        if proof.cgroup_path.file_name() != Some(std::ffi::OsStr::new(&bound)) {
            return Err(containment("exit proof is not from the slot's bound run"));
        }
        let index = slot.index;
        self.with_slot_lock(&slot, move |root, claim| match claim {
            None => Ok(()),
            Some(claim) if claim.run_id.as_deref() == Some(claim.token.as_str()) => {
                unclaim(root, index)
            }
            Some(_) => Err(containment("exit proof is not from the slot's bound run")),
        })
        .await
    }
}

/// One claim found by [`WorktreePool::claims`]; `bound` means `bind_run` recorded its run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolClaim {
    pub slot: Slot,
    pub bound: bool,
}

/// The `n` of every `pool-<n>.owner` in `pool_root`, whatever the pool's current capacity.
fn owner_indices(pool_root: &Path) -> std::io::Result<Vec<u32>> {
    let mut indices = Vec::new();
    for entry in std::fs::read_dir(pool_root)? {
        let name = entry?.file_name();
        let index = name
            .to_str()
            .and_then(|name| {
                name.strip_prefix("pool-")?
                    .strip_suffix(".owner")?
                    .parse()
                    .ok()
            })
            .filter(|index| name.to_str() == Some(owner_name(*index).as_str()));
        indices.extend(index);
    }
    Ok(indices)
}

/// Directories directly under `dir` (symlinks followed, so no claim hides behind one); a missing `dir` has none.
fn subdirs(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if std::fs::metadata(&path)?.is_dir() {
            dirs.push(path);
        }
    }
    Ok(dirs)
}

/// A fresh `pool-<n>/{slot.git, tree}` with the lane's `tree/.git` gitfile; nothing a previous run left survives.
/// Daemon-side git never reads that gitfile: it always runs with an explicit `GIT_DIR`.
fn rebuild(root: &fs_at::DirHandle, index: u32, gitfile: &[u8]) -> Result<(), DaemonError> {
    fs_at::remove(root, slot_name(index))?;
    let slot = fs_at::ensure_dir(root, Path::new(&slot_name(index)))?;
    fs_at::ensure_dir(&slot, Path::new("slot.git"))?;
    let tree = fs_at::ensure_dir(&slot, Path::new("tree"))?;
    fs_at::create_new(&tree, ".git", gitfile)?;
    Ok(())
}

/// One path the lane's index stages differently from HEAD, as a porcelain v2 changed-entry record.
struct StagedRecord {
    path: Vec<u8>,
    porcelain: Vec<u8>,
}

type TreeEntry = (u32, [u8; 20]);

/// Parses `ls-tree -r -z --full-tree` (`<mode> <type> <oid>\t<path>\0` per entry, every record complete) by path.
fn tree_entries(raw: &[u8]) -> Result<std::collections::BTreeMap<Vec<u8>, TreeEntry>, DaemonError> {
    let malformed = || containment("HEAD's tree listing is malformed");
    let mut entries = std::collections::BTreeMap::new();
    let mut rest = raw;
    while !rest.is_empty() {
        let end = rest.iter().position(|b| *b == 0).ok_or_else(malformed)?;
        let (record, tail) = (&rest[..end], &rest[end + 1..]);
        rest = tail;
        let tab = record
            .iter()
            .position(|b| *b == b'\t')
            .ok_or_else(malformed)?;
        let (meta, path) = (&record[..tab], &record[tab + 1..]);
        let parts: Vec<&[u8]> = meta.split(|b| *b == b' ').collect();
        let [mode, kind, oid] = parts[..] else {
            return Err(malformed());
        };
        let mode = std::str::from_utf8(mode)
            .ok()
            .filter(|mode| mode.len() == 6)
            .and_then(|mode| u32::from_str_radix(mode, 8).ok())
            .ok_or_else(malformed)?;
        let expected: &[u8] = if mode == 0o160000 { b"commit" } else { b"blob" };
        let oid = <[u8; 20]>::try_from(hex::decode(oid).map_err(|_| malformed())?.as_slice())
            .map_err(|_| malformed())?;
        if kind != expected
            || path.is_empty()
            || entries.insert(path.to_vec(), (mode, oid)).is_some()
        {
            return Err(malformed());
        }
    }
    Ok(entries)
}

/// Compares index entries with HEAD by exact mode, oid and path; intent-to-add is absent (as `write-tree`), unmerged dirty.
fn staged_records(
    mut head: std::collections::BTreeMap<Vec<u8>, TreeEntry>,
    entries: Vec<index::Entry>,
) -> Vec<StagedRecord> {
    let mut records: Vec<StagedRecord> = Vec::new();
    for entry in entries {
        if entry.stage == 0 && entry.intent_to_add {
            continue;
        }
        let at_head = head.remove(&entry.path);
        if records.last().is_some_and(|last| last.path == entry.path) {
            continue;
        }
        let kind = match at_head {
            _ if entry.stage != 0 => b'U',
            None => b'A',
            Some(at_head) if at_head == (entry.mode, entry.oid) => continue,
            Some(_) => b'M',
        };
        records.push(staged_record(
            kind,
            &entry.path,
            at_head,
            Some((entry.mode, entry.oid)),
        ));
    }
    for (path, at_head) in head {
        records.push(staged_record(b'D', &path, Some(at_head), None));
    }
    records
}

fn staged_record(
    kind: u8,
    path: &[u8],
    head: Option<TreeEntry>,
    index: Option<TreeEntry>,
) -> StagedRecord {
    let side = |entry: Option<TreeEntry>| entry.unwrap_or((0, [0; 20]));
    let ((mode_head, oid_head), (mode_index, oid_index)) = (side(head), side(index));
    let meta = format!(
        "1 {}. N... {mode_head:06o} {mode_index:06o} {mode_index:06o} {} {} ",
        char::from(kind),
        hex::encode(oid_head),
        hex::encode(oid_index),
    );
    StagedRecord {
        path: path.to_vec(),
        porcelain: [meta.as_bytes(), path, b"\0"].concat(),
    }
}

/// A run changed something when its tree is dirty or its HEAD moved off the dispatched commit.
pub fn changed(status_porcelain: &[u8], head_sha: &str, dispatched_sha: &str) -> bool {
    !status_porcelain.is_empty() || head_sha != dispatched_sha
}

/// The paths a `status --porcelain=v2 -z` output already names.
fn porcelain_paths(status: &[u8]) -> std::collections::HashSet<Vec<u8>> {
    let mut paths = std::collections::HashSet::new();
    let mut records = status.split(|byte| *byte == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        let fields = match record.first() {
            Some(b'1') => 9,
            Some(b'2') => 10,
            Some(b'u') => 11,
            Some(b'?' | b'!') => 2,
            _ => continue,
        };
        if record.first() == Some(&b'2') {
            records.next();
        }
        if let Some(path) = record.splitn(fields, |byte| *byte == b' ').nth(fields - 1) {
            paths.insert(path.to_vec());
        }
    }
    paths
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::process::Command;
    use std::sync::Arc;

    use super::*;
    use crate::containment::{ContainmentPolicy, SpawnIo};
    use crate::mesh::MeshRuntime;
    use crate::mesh::clock::SystemBootClock;
    use crate::mesh::git::NoLedger;
    use crate::mesh::lane_process;

    struct Fixture {
        root: PathBuf,
        sandbox: GitSandbox,
        launcher: lane_process::LaneLauncher,
        sock_dir: PathBuf,
        mirror: PathBuf,
        sha: String,
    }

    fn host_git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "protocol.file.allow=always",
                "-C",
            ])
            .arg(repo)
            .args(args)
            .output()
            .expect("host git");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    }

    impl Fixture {
        fn new() -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            let root = PathBuf::from(format!("/tmp/akw-{}", &id[id.len() - 8..]));
            for dir in [
                "state",
                "data/ro",
                "data/src",
                "data/mirror.git",
                "data/pools",
            ] {
                std::fs::create_dir_all(root.join(dir)).expect("dir");
            }
            let runtime = MeshRuntime::new(Arc::new(SystemBootClock));
            let launcher = lane_process::test_launcher(&runtime, crate::SHIM_ENTRY);
            let sandbox = GitSandbox::new(
                ContainmentPolicy::new(),
                &root.join("state"),
                launcher.clone(),
                runtime.clock().clone(),
            )
            .expect("sandbox");
            let sock_dir =
                crate::containment::ensure_agent_socket_dir(&root.join("state"), "lane-t")
                    .expect("lane sock dir");
            let src = root.join("data/src");
            host_git(&src, &["init", "-q", "-b", "main"]);
            std::fs::create_dir_all(src.join("dir")).expect("dir");
            std::fs::write(src.join("dir/a.txt"), "a\n").expect("write");
            std::fs::write(src.join("dir/empty"), "").expect("write");
            host_git(&src, &["add", "-A"]);
            host_git(&src, &["commit", "-q", "-m", "one"]);
            let sha = host_git(&src, &["rev-parse", "HEAD"]);
            let mirror = root.join("data/mirror.git");
            ContainedGit::private(&sandbox, &mirror, &mirror, &root.join("data/ro"))
                .init()
                .expect("mirror");
            host_git(
                &src,
                &[
                    "push",
                    "-q",
                    mirror.to_str().expect("utf8"),
                    "main:refs/akort/staging/d/a",
                ],
            );
            Self {
                root,
                sandbox,
                launcher,
                sock_dir,
                mirror,
                sha,
            }
        }

        fn pool(&self, repo: &str, trust: &str, capacity: u32) -> WorktreePool {
            WorktreePool::open(
                &self.sandbox,
                &self.root.join("data/pools").join(repo).join(trust),
                &self.mirror,
                &self.root.join("data/ro"),
                capacity,
            )
            .expect("pool")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn exited(run_id: &str) -> ProcIdentity {
        ProcIdentity {
            cgroup_path: PathBuf::from(format!("/sys/fs/cgroup/akortd-runs/run-{run_id}")),
            shim_pid: None,
            start_identity: None,
            boot_id: "b".into(),
            state: ProcState::Exited,
            exited_at_ms: Some(1),
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn slots_check_out_clean_and_reuse_only_after_exit_proof() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        assert_eq!(
            std::fs::read_to_string(slot.tree.join("dir/a.txt")).expect("file"),
            "a\n"
        );
        assert!(
            pool.acquire("d2", &fx.sha).await.is_err(),
            "capacity 1 is exhausted"
        );
        let run = pool.bind_run(&slot).await.expect("bind");
        assert_eq!(run, slot.run_id());

        std::fs::write(slot.tree.join("dir/a.txt"), "dirty\n").expect("dirty");
        std::fs::write(slot.tree.join("untracked"), "u").expect("untracked");
        assert!(!pool.status(&slot).await.expect("status").is_empty());

        let mut running = exited(&run);
        running.state = ProcState::Running;
        running.exited_at_ms = None;
        assert!(
            pool.release(slot.clone(), &running).await.is_err(),
            "no GC before exit proof"
        );
        pool.release(slot, &exited(&run)).await.expect("release");

        let again = pool.acquire("d2", &fx.sha).await.expect("reacquire");
        assert_eq!(
            std::fs::read_to_string(again.tree.join("dir/a.txt")).expect("file"),
            "a\n"
        );
        assert!(!again.tree.join("untracked").exists());
        assert!(pool.status(&again).await.expect("status").is_empty());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn release_is_bound_to_the_claim_and_its_run() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        assert!(
            pool.release(slot.clone(), &exited(slot.run_id()))
                .await
                .is_err(),
            "no run bound yet"
        );
        let run = pool.bind_run(&slot).await.expect("bind");
        assert!(pool.bind_run(&slot).await.is_err(), "one run per claim");
        assert!(
            pool.release(slot.clone(), &exited("r2")).await.is_err(),
            "another run's exit proof"
        );

        let proof = exited(&run);
        let (a, b) = tokio::join!(
            pool.release(slot.clone(), &proof),
            pool.release(slot.clone(), &proof)
        );
        assert!(a.is_ok() && b.is_ok(), "release is idempotent: {a:?} {b:?}");
        assert!(!pool.root.join(owner_name(slot.index)).exists());

        let again = pool.acquire("d1", &fx.sha).await.expect("reacquire");
        assert_eq!(again.index, slot.index);
        let again_run = pool.bind_run(&again).await.expect("bind");
        assert!(
            pool.release(slot.clone(), &exited(&again_run))
                .await
                .is_err(),
            "a stale handle with the same dispatch released the new claim"
        );
        assert!(again.tree.join("dir/a.txt").exists());
        assert!(pool.root.join(owner_name(again.index)).exists());
        pool.release(again, &exited(&again_run))
            .await
            .expect("release");
        assert!(!pool.root.join(owner_name(slot.index)).exists());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn release_is_idempotent_and_never_touches_a_later_claim() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let proof = exited(&pool.bind_run(&slot).await.expect("bind"));
        pool.release(slot.clone(), &proof).await.expect("release");
        pool.release(slot.clone(), &proof)
            .await
            .expect("a retry after the claim is gone succeeds");

        let again = pool.acquire("d1", &fx.sha).await.expect("reacquire");
        let again_run = pool.bind_run(&again).await.expect("bind");
        pool.release(slot.clone(), &proof)
            .await
            .expect("the stale claim is still released");
        assert!(
            pool.root.join(owner_name(again.index)).exists(),
            "the later claim survived"
        );
        assert!(again.tree.join("dir/a.txt").exists());
        pool.release(again, &exited(&again_run))
            .await
            .expect("release");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn claims_list_every_claim_and_claims_at_finds_them_without_a_pool() {
        let fx = Fixture::new();
        let work_root = fx.root.join("data");
        assert!(
            WorktreePool::claims_at(&work_root)
                .expect("scan")
                .is_empty()
        );
        let pool = fx.pool("repo1", "trusted", 2);
        let bound = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let run = pool.bind_run(&bound).await.expect("bind");
        let unbound = pool.acquire("d2", &fx.sha).await.expect("acquire");

        let mut claims = pool.claims().await.expect("claims");
        claims.sort_by_key(|claim| claim.slot.index);
        assert_eq!(
            claims,
            [
                PoolClaim {
                    slot: bound.clone(),
                    bound: true
                },
                PoolClaim {
                    slot: unbound.clone(),
                    bound: false
                },
            ]
        );
        let mut owners = WorktreePool::claims_at(&work_root).expect("scan");
        owners.sort();
        assert_eq!(
            owners,
            [
                pool.root.join(owner_name(bound.index)),
                pool.root.join(owner_name(unbound.index))
            ]
        );

        let narrower = fx.pool("repo1", "trusted", 1);
        assert_eq!(
            narrower.claims().await.expect("claims").len(),
            2,
            "capacity never hides a claim"
        );
        pool.release(bound, &exited(&run)).await.expect("release");
        pool.release_unbound(unbound).await.expect("release");
        assert!(pool.claims().await.expect("claims").is_empty());
        assert!(
            WorktreePool::claims_at(&work_root)
                .expect("scan")
                .is_empty()
        );
        assert_eq!(
            WorktreePool::claims_at(&fx.root.join("absent"))
                .expect_err("a missing work root")
                .kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn slot_git_runs_carry_the_claim_prefix() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let io = SpawnIo {
            stdin: std::process::Stdio::piped(),
            stdout: std::process::Stdio::null(),
            stderr: std::process::Stdio::null(),
        };
        let process = pool
            .git(&slot)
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
        let _ = process.wait().await.expect("exit proof");
        let prefix = format!("run-git-{}-", WorktreePool::claim_prefix(&slot));
        assert!(name.starts_with(&prefix), "{name} lacks {prefix}");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_reclaimed_slot_rejects_the_previous_runs_exit_proof() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let first = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let old_run = pool.bind_run(&first).await.expect("bind");
        let old_proof = exited(&old_run);
        pool.release(first, &old_proof).await.expect("release");

        let again = pool.acquire("d1", &fx.sha).await.expect("reacquire");
        let new_run = pool.bind_run(&again).await.expect("bind");
        assert_ne!(new_run, old_run, "a new claim reused the old run id");
        assert!(
            pool.release(again.clone(), &old_proof).await.is_err(),
            "the new claim accepted the old run's exit proof"
        );
        assert!(pool.root.join(owner_name(again.index)).exists());
        pool.release(again, &exited(&new_run))
            .await
            .expect("release");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_failed_bind_frees_the_claim() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let owner = pool.root.join(owner_name(slot.index));
        let mut perms = std::fs::metadata(&owner).expect("owner").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o444);
        std::fs::set_permissions(&owner, perms).expect("read-only marker");

        assert!(pool.bind_run(&slot).await.is_err(), "bind must fail");
        assert!(!owner.exists(), "a failed bind stranded the claim");
        let again = pool
            .acquire("d2", &fx.sha)
            .await
            .expect("slot is free again");
        assert_eq!(again.index, slot.index);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn an_unbound_claim_can_be_released_but_a_bound_one_cannot() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        pool.release_unbound(slot.clone())
            .await
            .expect("release unbound");
        assert!(
            pool.release_unbound(slot).await.is_err(),
            "a stale handle released twice"
        );

        let again = pool
            .acquire("d2", &fx.sha)
            .await
            .expect("slot is free again");
        let run = pool.bind_run(&again).await.expect("bind");
        assert!(
            pool.release_unbound(again.clone()).await.is_err(),
            "a bound run was freed without its exit proof"
        );
        pool.release(again, &exited(&run)).await.expect("release");
    }

    /// The crash window between `bind_run` and `spawning`: bound, never exec'd, no cgroup. Boot frees it;
    /// a populated run cgroup for that claim keeps it.
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    #[tokio::test]
    async fn a_claim_stranded_between_bind_and_spawning_is_recovered_only_when_its_cgroup_is_empty()
    {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let run = pool.bind_run(&slot).await.expect("bind");
        assert!(pool.release_unbound(slot.clone()).await.is_err());

        let root = CgroupRoot::ensure().expect("delegated cgroup v2");
        let cgroup = root.runs.join(format!("run-{run}"));
        std::fs::create_dir(&cgroup).expect("run cgroup");
        let mut sleeper = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .expect("sleep");
        std::fs::write(cgroup.join("cgroup.procs"), sleeper.id().to_string()).expect("join");
        assert!(
            pool.release_stranded(slot.clone()).await.is_err(),
            "a live process in the claim's cgroup keeps the slot"
        );
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        RunCgroup::at(&cgroup)
            .expect("cgroup")
            .exited()
            .await
            .expect("empty");
        std::fs::remove_dir(&cgroup).expect("rmdir");

        pool.release_stranded(slot.clone())
            .await
            .expect("recovered");
        assert!(pool.release_stranded(slot).await.is_err(), "released once");
        pool.acquire("d2", &fx.sha)
            .await
            .expect("the slot is free again");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_forged_bound_run_line_is_refused() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let owner = pool.root.join(owner_name(slot.index));
        let marker = std::fs::read_to_string(&owner).expect("owner");
        std::fs::write(&owner, format!("{marker}r1\n")).expect("forge");
        assert!(
            pool.release(slot, &exited("r1")).await.is_err(),
            "release trusted a run id not derived from the claim"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn reuse_rebuilds_slot_git_without_following_planted_symlinks() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let outside = fx.root.join("data/outside");
        std::fs::create_dir_all(&outside).expect("outside");
        std::fs::write(outside.join("keep"), "k").expect("keep");
        std::fs::write(outside.join("alternates"), "/outside\n").expect("alternates");

        std::fs::remove_dir_all(&slot.tree).expect("rm tree");
        std::os::unix::fs::symlink(&outside, &slot.tree).expect("tree symlink");
        let objects_info = slot.slot_git.join("objects/info");
        std::fs::remove_dir_all(&objects_info).expect("rm objects/info");
        std::os::unix::fs::symlink(&outside, &objects_info).expect("info symlink");
        std::os::unix::fs::symlink(&outside, slot.slot_git.join("hooks")).expect("hooks");
        std::fs::write(slot.slot_git.join("stale-metadata"), "x").expect("stale");

        assert!(
            pool.status(&slot).await.is_err(),
            "sealing must refuse a symlinked objects/info"
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("alternates")).expect("alternates"),
            "/outside\n"
        );
        let run = pool.bind_run(&slot).await.expect("bind");
        pool.release(slot, &exited(&run)).await.expect("release");
        assert!(outside.join("keep").exists(), "release followed a symlink");
        assert!(outside.join("alternates").exists());

        let slot = pool.acquire("d2", &fx.sha).await.expect("rebuilt");
        assert!(!slot.slot_git.join("stale-metadata").exists());
        for dir in [&slot.tree, &slot.slot_git.join("objects/info")] {
            assert!(
                std::fs::symlink_metadata(dir).expect("dir").is_dir(),
                "{dir:?}"
            );
        }
        assert!(
            !outside.join("dir").exists(),
            "checkout went through the symlink"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn caches_are_isolated_by_repo_and_trust_profile() {
        let fx = Fixture::new();
        let trusted = fx.pool("repo1", "trusted", 1);
        let untrusted = fx.pool("repo1", "untrusted", 1);
        let other = fx.pool("repo2", "trusted", 1);
        assert_ne!(trusted.root, untrusted.root);
        assert_ne!(trusted.root, other.root);
        let a = trusted.acquire("d1", &fx.sha).await.expect("a");
        let b = untrusted.acquire("d2", &fx.sha).await.expect("b");
        assert_ne!(a.path, b.path);
        assert!(WorktreePool::open(&fx.sandbox, Path::new("/"), &fx.mirror, &fx.root, 1).is_err());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_symlinked_pool_root_is_refused() {
        let fx = Fixture::new();
        let base = fx.root.join("data/pools");
        std::fs::create_dir_all(base.join("repo3")).expect("repo");
        std::os::unix::fs::symlink(fx.root.join("data/ro"), base.join("repo3/trusted"))
            .expect("symlink");
        assert!(
            WorktreePool::open(
                &fx.sandbox,
                &base.join("repo3/trusted"),
                &fx.mirror,
                &fx.root,
                1
            )
            .is_err()
        );
    }

    struct LaneRun {
        code: i32,
        stdout: String,
        stderr: String,
    }

    /// Runs `script` the way the lane agent runs: contained in the slot tree, plus the given git mounts.
    async fn lane_sh(fx: &Fixture, slot: &Slot, mounts: &LaneGitMounts, script: &str) -> LaneRun {
        let mut spec =
            crate::containment::WorkerSandboxSpec::new("lane-t", &slot.tree, &fx.sock_dir);
        for path in &mounts.rw {
            spec = spec.with_allowed_rw_path(path);
        }
        for path in &mounts.ro {
            spec = spec.with_allowed_ro_path(path);
        }
        let io = SpawnIo {
            stdin: std::process::Stdio::null(),
            stdout: std::process::Stdio::piped(),
            stderr: std::process::Stdio::piped(),
        };
        let spawn = lane_process::contained(
            ContainmentPolicy::new(),
            spec,
            "/bin/sh".into(),
            vec!["-c".into(), script.into()],
            io,
        );
        let limits = lane_process::RunLimits {
            memory_bytes: 512 * 1024 * 1024,
            pids: 64,
            cpu_millicores: 1000,
            fsize_bytes: Some(64 * 1024 * 1024),
            nofile: Some(256),
        };
        let run_id = uuid::Uuid::now_v7().simple().to_string();
        let launched = fx
            .launcher
            .launch(&NoLedger, &run_id, &limits, spawn)
            .await
            .expect("launch");
        let lane_process::Launched {
            mut identity,
            child,
            ..
        } = launched;
        let out = child.wait_with_output().await.expect("wait");
        fx.launcher
            .finish(&NoLedger, &mut identity)
            .await
            .expect("exit proof");
        LaneRun {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).trim().to_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    const LANE_GIT: &str = "git -c user.name=l -c user.email=l@l";

    async fn daemon_git(pool: &WorktreePool, slot: &Slot, args: &[&str]) -> String {
        let out = pool
            .git(slot)
            .run(args)
            .await
            .expect("run")
            .ok("git")
            .expect("ok");
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    }

    /// Plain host git on the slot with no overrides: shows what a lane plant does to an unprotected reader.
    fn unprotected_git(slot: &Slot, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(&slot.slot_git)
            .args(args)
            .output()
            .expect("host git");
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_lane_with_its_git_mounts_commits_into_slot_git() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        assert_eq!(
            std::fs::read(slot.tree.join(".git")).expect("gitfile"),
            format!("gitdir: {}\n", slot.slot_git.display()).into_bytes()
        );
        assert!(
            pool.status(&slot).await.expect("status").is_empty(),
            "the gitfile shows up as a change"
        );
        let mounts = pool.lane_git_mounts(&slot);
        assert_eq!(
            mounts,
            LaneGitMounts {
                rw: vec![slot.slot_git.clone()],
                ro: vec![fx.mirror.join("objects")],
            }
        );

        let lane = lane_sh(
            &fx,
            &slot,
            &mounts,
            &format!("set -e; echo b > dir/a.txt; {LANE_GIT} commit -qam lane; git rev-parse HEAD"),
        )
        .await;
        assert_eq!(lane.code, 0, "{}", lane.stderr);

        pool.reseal(&slot).expect("reseal");
        assert_eq!(
            daemon_git(&pool, &slot, &["rev-parse", "HEAD"]).await,
            lane.stdout
        );
        assert_ne!(lane.stdout, fx.sha);
        assert_eq!(
            daemon_git(&pool, &slot, &["rev-parse", "HEAD^"]).await,
            fx.sha
        );
        assert_eq!(
            daemon_git(&pool, &slot, &["show", "HEAD:dir/a.txt"]).await,
            "b"
        );
        assert!(pool.status(&slot).await.expect("status").is_empty());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn the_lane_reads_but_never_writes_the_mirror() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let objects = fx.mirror.join("objects");
        let before = std::fs::read(objects.join("info/alternates")).expect("alternates");
        let script = format!(
            "M={m}; ls \"$M\" >/dev/null || exit 8; git cat-file -e {sha} || exit 7; \
             touch \"$M/planted\" 2>/dev/null && exit 9; \
             echo /elsewhere >> \"$M/info/alternates\" 2>/dev/null && exit 9; \
             rm -rf \"$M/pack\" 2>/dev/null; \
             {LANE_GIT} commit -q --allow-empty -m e || exit 6; exit 0",
            m = objects.display(),
            sha = fx.sha,
        );
        let lane = lane_sh(&fx, &slot, &pool.lane_git_mounts(&slot), &script).await;
        assert_eq!(lane.code, 0, "{}", lane.stderr);
        assert!(!objects.join("planted").exists());
        assert!(
            objects.join("pack").is_dir(),
            "the lane removed mirror packs"
        );
        assert_eq!(
            std::fs::read(objects.join("info/alternates")).expect("alternates"),
            before
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn reseal_neutralises_planted_hooks_config_alternates_and_gitfile() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let marker = slot.path.join("marker");
        let decoy = slot.tree.join("decoy.git");
        host_git(
            &fx.root.join("data/src"),
            &["clone", "-q", "--bare", ".", decoy.to_str().expect("utf8")],
        );
        let decoy_head = host_git(
            &decoy,
            &[
                "commit-tree",
                "-m",
                "decoy",
                &format!("{}^{{tree}}", fx.sha),
            ],
        );
        host_git(&decoy, &["update-ref", "HEAD", &decoy_head]);
        let script = format!(
            r#"set -e; G={g}; mkdir -p "$G/hooks"
            for h in reference-transaction pre-commit post-checkout post-index-change; do
              printf '#!/bin/sh\ntouch {marker}\n' > "$G/hooks/$h"; chmod +x "$G/hooks/$h"; done
            printf '[core]\n\tfsmonitor = touch {marker}\n' > "$G/evil.cfg"
            printf '[include]\n\tpath = %s/evil.cfg\n[alias]\n\tst = !touch {marker}\n' "$G" >> "$G/config"
            echo {decoy}/objects > "$G/objects/info/alternates"
            echo /etc > "$G/commondir"
            mkdir -p "$G/info"; echo '*' > "$G/info/exclude"
            printf 'gitdir: {decoy}\n' > .git
            echo untracked > hidden.txt"#,
            g = slot.slot_git.display(),
            marker = marker.display(),
            decoy = decoy.display(),
        );
        let lane = lane_sh(&fx, &slot, &pool.lane_git_mounts(&slot), &script).await;
        assert_eq!(lane.code, 0, "{}", lane.stderr);

        pool.reseal(&slot).expect("reseal");
        let git = &slot.slot_git;
        assert!(!git.join("hooks").exists() && !git.join("info").exists());
        assert!(!git.join("commondir").exists());
        let config = std::fs::read_to_string(git.join("config")).expect("config");
        assert!(
            !config.contains("include") && !config.contains("alias"),
            "{config}"
        );
        assert_eq!(
            std::fs::read_to_string(git.join("objects/info/alternates")).expect("alternates"),
            format!("{}\n", fx.mirror.join("objects").display())
        );

        assert_eq!(
            daemon_git(&pool, &slot, &["rev-parse", "HEAD"]).await,
            fx.sha
        );
        let decoy_read = pool
            .git(&slot)
            .run(&["cat-file", "-e", &decoy_head])
            .await
            .expect("run");
        assert!(
            !decoy_read.success(),
            "the decoy store is still an alternate"
        );
        let status = pool.status(&slot).await.expect("status");
        assert!(
            String::from_utf8_lossy(&status).contains("hidden.txt"),
            "info/exclude still hides lane files"
        );
        let origins = daemon_git(&pool, &slot, &["config", "--list", "--show-origin"]).await;
        let own = format!("file:{}", git.join("config").display());
        for line in origins.lines() {
            assert!(
                line.starts_with(&own) || line.starts_with("command line:"),
                "{line}"
            );
        }
        pool.git(&slot)
            .run(&["update-ref", "refs/heads/x", &fx.sha])
            .await
            .expect("run")
            .ok("update-ref")
            .expect("ok");
        assert!(!marker.exists(), "a planted hook or helper ran");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn reseal_stops_planted_history_rewrites() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let mounts = pool.lane_git_mounts(&slot);
        let lane = lane_sh(
            &fx,
            &slot,
            &mounts,
            &format!(
                "set -e; echo b > dir/a.txt; {LANE_GIT} commit -qam one; \
                 echo c > dir/c.txt; git add dir/c.txt; {LANE_GIT} commit -qm two; \
                 git rev-parse HEAD^ HEAD; \
                 {LANE_GIT} commit-tree -p {sha} -m decoy {sha}^{{tree}}",
                sha = fx.sha
            ),
        )
        .await;
        assert_eq!(lane.code, 0, "{}", lane.stderr);
        let shas: Vec<&str> = lane.stdout.lines().collect();
        let (one, two, decoy) = (shas[0], shas[1], shas[2]);
        let range = format!("{}..HEAD", fx.sha);
        let truth_log = format!("{two}\n{one}");
        let truth_diff = "dir/a.txt\ndir/c.txt";
        let shallow = format!("echo {two} > shallow");
        let grafts = format!(
            "mkdir -p info; echo '{two} {sha}' > info/grafts",
            sha = fx.sha
        );
        let replace = format!("git replace {two} {decoy}");
        let packed_replace = format!("git replace {two} {decoy}; git pack-refs --all");
        let plants = [
            ("shallow", shallow.as_str()),
            ("grafts", grafts.as_str()),
            ("replace", replace.as_str()),
            ("packed replace", packed_replace.as_str()),
        ];
        for (name, plant) in plants {
            let script = format!("set -e; cd {}; {plant}", slot.slot_git.display());
            let lane = lane_sh(&fx, &slot, &mounts, &script).await;
            assert_eq!(lane.code, 0, "{name}: {}", lane.stderr);
            assert_ne!(
                unprotected_git(&slot, &["rev-list", &range]),
                truth_log,
                "{name}: the plant does not alter an unprotected reader"
            );
            pool.reseal(&slot).expect("reseal");
            assert_eq!(
                daemon_git(&pool, &slot, &["rev-list", &range]).await,
                truth_log,
                "{name}"
            );
            assert_eq!(
                daemon_git(&pool, &slot, &["diff", "--name-only", &fx.sha, "HEAD"]).await,
                truth_diff,
                "{name}"
            );
            assert!(!slot.slot_git.join("refs/replace").exists(), "{name}");
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn reseal_stops_a_forged_commit_graph() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let mounts = pool.lane_git_mounts(&slot);
        let lane = lane_sh(
            &fx,
            &slot,
            &mounts,
            &format!(
                "set -e; echo b > dir/a.txt; {LANE_GIT} commit -qam one; \
                 echo c > dir/c.txt; git add dir/c.txt; {LANE_GIT} commit -qm two; \
                 echo d > dir/d.txt; git add dir/d.txt; {LANE_GIT} commit -qm three; \
                 git rev-parse HEAD~2 HEAD~1 HEAD; \
                 git rev-parse HEAD | git commit-graph write --stdin-commits"
            ),
        )
        .await;
        assert_eq!(lane.code, 0, "{}", lane.stderr);
        let shas: Vec<&str> = lane.stdout.lines().collect();
        let (one, two, three) = (shas[0], shas[1], shas[2]);
        // The tip is parsed from its object, so the forged entry is a commit below it.
        forge_first_parent(
            &slot.slot_git.join("objects/info/commit-graph"),
            two,
            &fx.sha,
        );
        let range = format!("{}..HEAD", fx.sha);
        assert_eq!(
            unprotected_git(&slot, &["rev-list", &range]),
            format!("{three}\n{two}"),
            "the forged graph does not hide commit one from an unprotected reader"
        );

        pool.reseal(&slot).expect("reseal");
        assert!(!slot.slot_git.join("objects/info/commit-graph").exists());
        assert_eq!(
            daemon_git(&pool, &slot, &["rev-list", &range]).await,
            format!("{three}\n{two}\n{one}")
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn an_edit_hidden_by_a_lane_index_flag_still_shows_in_status() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 2);
        for (n, flag) in ["--assume-unchanged", "--skip-worktree"]
            .into_iter()
            .enumerate()
        {
            let slot = pool
                .acquire(&format!("d{n}"), &fx.sha)
                .await
                .expect("acquire");
            let lane = lane_sh(
                &fx,
                &slot,
                &pool.lane_git_mounts(&slot),
                &format!("set -e; git update-index {flag} dir/a.txt; echo hidden > dir/a.txt"),
            )
            .await;
            assert_eq!(lane.code, 0, "{flag}: {}", lane.stderr);
            let tree = slot.tree.to_str().expect("utf8");
            assert!(
                unprotected_git(&slot, &["--work-tree", tree, "status", "--porcelain=v2"])
                    .is_empty(),
                "{flag}: the lane's index hides the edit from a reader that trusts it"
            );

            pool.reseal(&slot).expect("reseal");
            let status = pool.status(&slot).await.expect("status");
            assert!(
                String::from_utf8_lossy(&status).contains("dir/a.txt"),
                "{flag}: the edit must show as dirty, got {status:?}"
            );
            assert!(changed(&status, &fx.sha, &fx.sha));
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_staged_edit_whose_working_copy_was_restored_still_shows_in_status() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let lane = lane_sh(
            &fx,
            &slot,
            &pool.lane_git_mounts(&slot),
            "set -e; echo staged > dir/a.txt; git add dir/a.txt; git restore --source=HEAD --worktree dir/a.txt",
        )
        .await;
        assert_eq!(lane.code, 0, "{}", lane.stderr);
        assert_eq!(
            unprotected_git(&slot, &["diff", "--cached", "--name-only"]),
            "dir/a.txt",
            "the lane really holds a staged-only edit"
        );

        pool.reseal(&slot).expect("reseal");
        let status = pool.status(&slot).await.expect("status");
        assert!(
            String::from_utf8_lossy(&status).contains("dir/a.txt"),
            "a staged-only edit must show as dirty, got {status:?}"
        );
        assert!(changed(&status, &fx.sha, &fx.sha));
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_hostile_lane_index_is_never_reported_clean() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let cases = [
            ("garbage", "echo junk > {g}/index"),
            (
                "truncated",
                "head -c 40 {g}/index > {g}/cut; mv {g}/cut {g}/index",
            ),
            ("missing", "rm {g}/index"),
            ("symlink", "rm {g}/index; ln -s /etc/passwd {g}/index"),
            (
                "split",
                "cd {g}/../tree && git update-index --split-index && ls {g}/sharedindex.*",
            ),
        ];
        for (n, (name, script)) in cases.into_iter().enumerate() {
            let slot = pool
                .acquire(&format!("d{n}"), &fx.sha)
                .await
                .expect("acquire");
            let lane = lane_sh(
                &fx,
                &slot,
                &pool.lane_git_mounts(&slot),
                &format!(
                    "set -e; {}",
                    script.replace("{g}", &slot.slot_git.display().to_string())
                ),
            )
            .await;
            assert_eq!(lane.code, 0, "{name}: {}", lane.stderr);

            pool.reseal(&slot).expect("reseal");
            let status = pool.status(&slot).await;
            assert!(
                !status.as_ref().is_ok_and(|status| status.is_empty()),
                "{name}: a hostile index must be refused or dirty, got {status:?}"
            );
            pool.release_unbound(slot).await.expect("free the slot");
        }
    }

    fn raw_oid(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
            .collect()
    }

    fn resign(bytes: &mut [u8]) {
        let body = bytes.len() - 20;
        let mut sha = super::super::quarantine::Sha1::default();
        sha.update(&bytes[..body]);
        bytes[body..].copy_from_slice(&sha.finalize());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_staged_edit_behind_a_stale_cache_tree_still_shows_in_status() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let lane = lane_sh(
            &fx,
            &slot,
            &pool.lane_git_mounts(&slot),
            "set -e; git read-tree HEAD; echo staged | git hash-object -w --stdin",
        )
        .await;
        assert_eq!(lane.code, 0, "{}", lane.stderr);
        let head_blob = unprotected_git(&slot, &["rev-parse", "HEAD:dir/a.txt"]);
        let index = slot.slot_git.join("index");
        let mut bytes = std::fs::read(&index).expect("index");
        assert!(
            bytes.windows(4).any(|w| w == b"TREE"),
            "the lane's index carries a cache-tree for HEAD"
        );
        let body = bytes.len() - 20;
        let from = raw_oid(&head_blob);
        let at = bytes[..body]
            .windows(20)
            .position(|w| w == from)
            .expect("entry oid");
        bytes[at..at + 20].copy_from_slice(&raw_oid(&lane.stdout));
        resign(&mut bytes);
        std::fs::write(&index, bytes).expect("lane-written index");
        assert!(
            unprotected_git(&slot, &["ls-files", "--stage"]).contains(&lane.stdout),
            "the index really stages the edit"
        );
        assert!(
            unprotected_git(&slot, &["diff-index", "--cached", "--name-only", "HEAD"]).is_empty(),
            "the stale cache-tree hides the edit from a cached diff"
        );

        pool.reseal(&slot).expect("reseal");
        let status = pool.status(&slot).await.expect("status");
        assert!(
            String::from_utf8_lossy(&status).contains("dir/a.txt"),
            "a staged edit behind a stale cache-tree must show as dirty, got {status:?}"
        );
        assert!(changed(&status, &fx.sha, &fx.sha));
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_staged_deletion_hidden_as_intent_to_add_still_shows_in_status() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        let slot = pool.acquire("d1", &fx.sha).await.expect("acquire");
        let lane = lane_sh(
            &fx,
            &slot,
            &pool.lane_git_mounts(&slot),
            "set -e; git rm -q --cached dir/empty; git add -N dir/empty; git ls-tree -r --name-only $(git write-tree)",
        )
        .await;
        assert_eq!(lane.code, 0, "{}", lane.stderr);
        assert!(
            !lane.stdout.contains("dir/empty"),
            "the staged tree drops the intent-to-add entry: {}",
            lane.stdout
        );
        assert_eq!(
            unprotected_git(&slot, &["ls-files", "--stage", "dir/empty"]),
            unprotected_git(&slot, &["ls-tree", "HEAD", "dir/empty"])
                .replacen(" blob ", " ", 1)
                .replacen('\t', " 0\t", 1),
            "the index entry still matches HEAD's mode and oid"
        );

        pool.reseal(&slot).expect("reseal");
        let status = pool.status(&slot).await.expect("status");
        assert!(
            String::from_utf8_lossy(&status).contains("dir/empty"),
            "a deletion staged as intent-to-add must show as dirty, got {status:?}"
        );
        assert!(changed(&status, &fx.sha, &fx.sha));
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_lane_index_with_a_bad_trailer_is_an_error() {
        let fx = Fixture::new();
        let pool = fx.pool("repo1", "trusted", 1);
        type Damage = fn(&mut Vec<u8>);
        let cases: [(&str, Damage); 2] = [
            ("corrupted checksum", |bytes| {
                let last = bytes.len() - 1;
                bytes[last] ^= 0xff;
            }),
            ("truncated by 10 bytes", |bytes| {
                bytes.truncate(bytes.len() - 10);
            }),
        ];
        for (n, (name, damage)) in cases.into_iter().enumerate() {
            let slot = pool
                .acquire(&format!("d{n}"), &fx.sha)
                .await
                .expect("acquire");
            let index = slot.slot_git.join("index");
            let mut bytes = std::fs::read(&index).expect("index");
            damage(&mut bytes);
            std::fs::write(&index, bytes).expect("lane-written index");

            pool.reseal(&slot).expect("reseal");
            let status = pool.status(&slot).await;
            assert!(status.is_err(), "{name}: must be an error, got {status:?}");
            pool.release_unbound(slot).await.expect("free the slot");
        }
    }

    #[test]
    fn tree_entries_need_complete_nul_terminated_records() {
        let (a, b) = ("aa".repeat(20), "bb".repeat(20));
        let raw = format!("100644 blob {a}\tdir/a.txt\0160000 commit {b}\tsub\0");
        let entries = tree_entries(raw.as_bytes()).expect("parse");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[b"sub".as_slice()].0, 0o160000);
        assert!(tree_entries(b"").expect("empty tree").is_empty());
        let bad = [
            format!("100644 blob {a}\tp"),
            format!("100644 blob {a}\tp\0\0"),
            format!("100644 blob {a}\t\0"),
            format!("100644 blob {a} p\0"),
            format!("100644 blob {a}\tp\0100644 blob {a}\tp\0"),
            format!("100644 commit {a}\tp\0"),
            format!("160000 blob {a}\tp\0"),
            format!("10644 blob {a}\tp\0"),
            format!("100644 blob {}\tp\0", &a[..38]),
            format!("100644 blob {}\tp\0", "zz".repeat(20)),
            format!("100644 blob {a} extra\tp\0"),
        ];
        for bad in bad {
            assert!(tree_entries(bad.as_bytes()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn staged_records_compare_every_entry_with_head() {
        let entry = |path: &str, mode, oid, stage| index::Entry {
            path: path.into(),
            mode,
            oid: [oid; 20],
            stage,
            intent_to_add: false,
        };
        let ita = |path: &str, oid| index::Entry {
            intent_to_add: true,
            ..entry(path, 0o100644, oid, 0)
        };
        let head = [
            ("same", (0o100644, [1; 20])),
            ("edited", (0o100644, [1; 20])),
            ("chmod", (0o100644, [1; 20])),
            ("gone", (0o100644, [1; 20])),
            ("conflict", (0o100644, [1; 20])),
            ("hidden", (0o100644, [1; 20])),
        ]
        .map(|(path, entry)| (path.as_bytes().to_vec(), entry))
        .into();
        let index = vec![
            entry("added", 0o100644, 2, 0),
            entry("chmod", 0o100755, 1, 0),
            entry("conflict", 0o100644, 1, 1),
            entry("conflict", 0o100644, 3, 2),
            entry("edited", 0o100644, 2, 0),
            ita("hidden", 1),
            ita("pending", 2),
            entry("same", 0o100644, 1, 0),
        ];
        let records = staged_records(head, index);
        let kinds: Vec<(String, u8)> = records
            .iter()
            .map(|r| {
                (
                    String::from_utf8_lossy(&r.path).into_owned(),
                    r.porcelain[2],
                )
            })
            .collect();
        let expected = [
            ("added", b'A'),
            ("chmod", b'M'),
            ("conflict", b'U'),
            ("edited", b'M'),
            ("gone", b'D'),
            ("hidden", b'D'),
        ];
        assert_eq!(kinds, expected.map(|(p, k)| (p.to_owned(), k)));
        let edited = &records[3].porcelain;
        assert_eq!(
            *edited,
            format!(
                "1 M. N... 100644 100644 100644 {} {} edited\0",
                "01".repeat(20),
                "02".repeat(20)
            )
            .into_bytes()
        );
        let all: Vec<u8> = records.iter().flat_map(|r| r.porcelain.clone()).collect();
        assert_eq!(porcelain_paths(&all).len(), 6);
    }

    /// Rewrites `commit`'s first parent in a commit-graph file to `parent`'s graph position.
    fn forge_first_parent(graph: &Path, commit: &str, parent: &str) {
        let mut bytes = std::fs::read(graph).expect("graph");
        let chunks = usize::from(bytes[6]);
        let (mut oidf, mut oidl, mut cdat) = (0, 0, 0);
        for i in 0..chunks {
            let entry = 8 + i * 12;
            let offset = u64::from_be_bytes(bytes[entry + 4..entry + 12].try_into().expect("8"));
            match &bytes[entry..entry + 4] {
                b"OIDF" => oidf = usize::try_from(offset).expect("offset"),
                b"OIDL" => oidl = usize::try_from(offset).expect("offset"),
                b"CDAT" => cdat = usize::try_from(offset).expect("offset"),
                _ => {}
            }
        }
        let count = usize::try_from(u32::from_be_bytes(
            bytes[oidf + 255 * 4..oidf + 256 * 4].try_into().expect("4"),
        ))
        .expect("count");
        let position = |hex: &str| {
            (0..count)
                .find(|i| {
                    let oid: String = bytes[oidl + i * 20..oidl + i * 20 + 20]
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect();
                    oid == hex
                })
                .unwrap_or_else(|| panic!("{hex} not in graph"))
        };
        let (at, to) = (position(commit), position(parent));
        let field = cdat + at * 36 + 20;
        bytes[field..field + 4].copy_from_slice(&u32::try_from(to).expect("pos").to_be_bytes());
        std::fs::remove_file(graph).expect("git writes the graph read-only");
        std::fs::write(graph, bytes).expect("write graph");
    }
}
