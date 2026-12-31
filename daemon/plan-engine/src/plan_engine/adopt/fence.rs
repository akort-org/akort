#[cfg(unix)]
use super::git_dirs::open_dir_nofollow_from_root;
#[cfg(target_os = "linux")]
use super::git_dirs::{read_regular_file_bounded, validate_symref_rel_path};
#[cfg(target_os = "linux")]
use crate::error::invalid;
use crate::error::unsupported;

pub const MAX_ADOPT_TREE_ENTRIES: usize = 65_536;
pub(super) const MAX_ADOPT_TREE_DEPTH: usize = 32;
pub(super) const MAX_GIT_META_BYTES: usize = 64 * 1024;
pub(super) const MAX_GIT_INDEX_BYTES: usize = 64 * 1024 * 1024;
pub(super) const MAX_GIT_PACKED_REFS_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug)]
struct WorktreeFenceSlot {
    #[cfg(target_os = "linux")]
    mutex: std::sync::Arc<tokio::sync::Mutex<()>>,
    waiters: std::sync::atomic::AtomicUsize,
    waiter_notify: tokio::sync::Notify,
}

type WorktreeFenceMap =
    parking_lot::Mutex<std::collections::HashMap<(u64, u64), std::sync::Weak<WorktreeFenceSlot>>>;

fn adopt_worktree_fences() -> &'static WorktreeFenceMap {
    static FENCES: std::sync::OnceLock<WorktreeFenceMap> = std::sync::OnceLock::new();
    FENCES.get_or_init(|| parking_lot::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(unix)]
fn worktree_lock_key(worktree: &std::path::Path) -> Result<(u64, u64), crate::error::Rejection> {
    let fd = open_dir_nofollow_from_root(worktree)?;
    let stat = rustix::fs::fstat(&fd).map_err(|_| unsupported())?;
    Ok((stat.st_dev as u64, stat.st_ino as u64))
}

#[cfg(not(unix))]
fn worktree_lock_key(worktree: &std::path::Path) -> Result<(u64, u64), crate::error::Rejection> {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(worktree.as_os_str().as_encoded_bytes());
    let hi = u64::from_le_bytes(digest[0..8].try_into().unwrap_or([0; 8]));
    let lo = u64::from_le_bytes(digest[8..16].try_into().unwrap_or([0; 8]));
    Ok((hi, lo))
}

#[cfg(target_os = "linux")]
struct WaiterCountGuard(std::sync::Arc<WorktreeFenceSlot>);

#[cfg(target_os = "linux")]
impl Drop for WaiterCountGuard {
    fn drop(&mut self) {
        self.0
            .waiters
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Exclusive per-worktree write fence held from off-lock evidence collection strictly past SQLite COMMIT,
/// implementing [`crate::mesh::bundle::EditFence`]. On Linux, attaches a non-blocking `inotify` watch set
/// across every worktree directory and Git metadata dir so `still_held()` catches any nested edit in O(1).
#[derive(Debug)]
pub struct AdoptWorkspaceFenceGuard {
    key: (u64, u64),
    _slot: Option<std::sync::Arc<WorktreeFenceSlot>>,
    _guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    active: std::sync::atomic::AtomicBool,
    tripped: std::sync::atomic::AtomicBool,
    #[cfg(target_os = "linux")]
    inotify_fd: Option<std::os::fd::OwnedFd>,
}

impl Drop for AdoptWorkspaceFenceGuard {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        self.active.store(false, Ordering::Release);
        self._guard.take();
        self._slot.take();
        let mut map = adopt_worktree_fences().lock();
        if map.get(&self.key).is_some_and(|w| w.strong_count() == 0) {
            map.remove(&self.key);
        }
    }
}

impl crate::mesh::bundle::EditFence for AdoptWorkspaceFenceGuard {
    fn still_held(&self) -> Result<(), crate::error::DaemonError> {
        use std::sync::atomic::Ordering;
        if !self.active.load(Ordering::Acquire) || self.tripped.load(Ordering::Acquire) {
            return Err(crate::error::DaemonError::Invalid(
                "adopt workspace edit fence lost".into(),
            ));
        }
        #[cfg(target_os = "linux")]
        {
            let Some(fd) = self.inotify_fd.as_ref() else {
                return Err(crate::error::DaemonError::Invalid(
                    "adopt workspace watcher missing".into(),
                ));
            };
            let mut buf = [0u8; 256];
            match rustix::io::read(fd, &mut buf) {
                Err(err)
                    if err == rustix::io::Errno::AGAIN || err == rustix::io::Errno::WOULDBLOCK => {}
                Ok(0) => {}
                Ok(_) | Err(_) => {
                    self.tripped.store(true, Ordering::Release);
                    return Err(crate::error::DaemonError::Invalid(
                        "adopt workspace mutated while fence held".into(),
                    ));
                }
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(crate::error::DaemonError::Invalid(
                "adopt workspace watcher unsupported on this platform".into(),
            ))
        }
    }
}

/// RAII cleanup for the weak worktree fence map entry if setup fails or is cancelled before guard construction.
#[cfg(target_os = "linux")]
struct SlotSetupCleanup {
    key: (u64, u64),
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    slot: Option<std::sync::Arc<WorktreeFenceSlot>>,
    armed: bool,
}

#[cfg(target_os = "linux")]
impl Drop for SlotSetupCleanup {
    fn drop(&mut self) {
        if self.armed {
            self.guard.take();
            self.slot.take();
            let mut map = adopt_worktree_fences().lock();
            if map.get(&self.key).is_some_and(|w| w.strong_count() == 0) {
                map.remove(&self.key);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn walk_inotify_watch_dir(
    inotify_fd: &std::os::fd::OwnedFd,
    watch_flags: rustix::fs::inotify::WatchFlags,
    dir_fd: std::os::fd::OwnedFd,
    dir_path: &std::path::Path,
    depth: usize,
    visited: &mut usize,
) -> Result<(), crate::error::Rejection> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, inotify, openat, statat};
    use std::os::unix::ffi::OsStrExt;

    let dir_flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    inotify::add_watch(inotify_fd, dir_path, watch_flags).map_err(|_| unsupported())?;
    let mut subdirs: Vec<std::ffi::CString> = Vec::new();
    {
        for entry in rustix::fs::Dir::read_from(&dir_fd).map_err(|_| unsupported())? {
            let entry = entry.map_err(|_| unsupported())?;
            let name = entry.file_name();
            if name == c"." || name == c".." {
                continue;
            }
            if depth == 0 && name == c".git" {
                continue;
            }
            *visited += 1;
            if *visited > MAX_ADOPT_TREE_ENTRIES {
                return Err(invalid());
            }
            let stat =
                statat(&dir_fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| unsupported())?;
            if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
                if depth + 1 > MAX_ADOPT_TREE_DEPTH {
                    return Err(invalid());
                }
                subdirs.push(name.to_owned());
            }
        }
    }
    // `Dir` handle is closed before recursing; at most one FD per depth level (`O(depth <= 32)`).
    for name in subdirs {
        let child_fd = openat(&dir_fd, name.as_c_str(), dir_flags, Mode::empty())
            .map_err(|_| unsupported())?;
        let child_path = dir_path.join(std::ffi::OsStr::from_bytes(name.as_bytes()));
        walk_inotify_watch_dir(
            inotify_fd,
            watch_flags,
            child_fd,
            &child_path,
            depth + 1,
            visited,
        )?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn init_adopt_inotify_watches(
    worktree: &std::path::Path,
    git_dir: Option<&std::path::Path>,
    common_dir: Option<&std::path::Path>,
) -> Result<std::os::fd::OwnedFd, crate::error::Rejection> {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};

    let fd =
        inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).map_err(|_| unsupported())?;
    let watch_flags = WatchFlags::MODIFY
        | WatchFlags::CLOSE_WRITE
        | WatchFlags::CREATE
        | WatchFlags::DELETE
        | WatchFlags::DELETE_SELF
        | WatchFlags::MOVE_SELF
        | WatchFlags::MOVED_FROM
        | WatchFlags::MOVED_TO
        | WatchFlags::ATTRIB
        | WatchFlags::DONT_FOLLOW
        | WatchFlags::ONLYDIR;

    let root_fd = open_dir_nofollow_from_root(worktree)?;
    let mut visited = 0usize;
    walk_inotify_watch_dir(&fd, watch_flags, root_fd, worktree, 0, &mut visited)?;

    if let Some(gd) = git_dir {
        inotify::add_watch(&fd, gd, watch_flags).map_err(|_| unsupported())?;
        if let Some(cd) = common_dir {
            if cd != gd {
                inotify::add_watch(&fd, cd, watch_flags).map_err(|_| unsupported())?;
            }
            if let Ok(head_bytes) = read_regular_file_bounded(&gd.join("HEAD"), MAX_GIT_META_BYTES)
                && let Ok(head_str) = std::str::from_utf8(&head_bytes)
                && let Some(symref) = head_str.trim().strip_prefix("ref:")
                && let Ok(rel) = validate_symref_rel_path(symref.trim())
                && let Some(ref_parent) = rel.parent()
            {
                let parent_path = cd.join(ref_parent);
                if open_dir_nofollow_from_root(&parent_path).is_ok() {
                    inotify::add_watch(&fd, &parent_path, watch_flags)
                        .map_err(|_| unsupported())?;
                }
            }
        }
    }
    Ok(fd)
}

#[doc(hidden)]
pub async fn acquire_adopt_workspace_fence_with_git(
    worktree: &std::path::Path,
    git_dir: Option<&std::path::Path>,
    common_dir: Option<&std::path::Path>,
) -> Result<std::sync::Arc<AdoptWorkspaceFenceGuard>, crate::error::Rejection> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (worktree, git_dir, common_dir);
        Err(unsupported())
    }
    #[cfg(target_os = "linux")]
    {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let canon = std::fs::canonicalize(worktree).map_err(|_| unsupported())?;
        let key = worktree_lock_key(&canon)?;
        let mut setup_cleanup = SlotSetupCleanup {
            key,
            guard: None,
            slot: Some({
                let mut map = adopt_worktree_fences().lock();
                if let Some(existing) = map.get(&key).and_then(std::sync::Weak::upgrade) {
                    existing
                } else {
                    let fresh = Arc::new(WorktreeFenceSlot {
                        mutex: Arc::new(tokio::sync::Mutex::new(())),
                        waiters: AtomicUsize::new(0),
                        waiter_notify: tokio::sync::Notify::new(),
                    });
                    map.insert(key, Arc::downgrade(&fresh));
                    fresh
                }
            }),
            armed: true,
        };
        let guard = {
            let slot_ref = setup_cleanup.slot.as_ref().ok_or_else(unsupported)?;
            slot_ref.waiters.fetch_add(1, Ordering::AcqRel);
            let _waiter = WaiterCountGuard(Arc::clone(slot_ref));
            slot_ref.waiter_notify.notify_waiters();
            slot_ref.mutex.clone().lock_owned().await
        };
        setup_cleanup.guard = Some(guard);
        let wt = canon.clone();
        let gd = git_dir.map(std::path::Path::to_path_buf);
        let cd = common_dir.map(std::path::Path::to_path_buf);
        let inotify_fd = Some(
            tokio::task::spawn_blocking(move || {
                init_adopt_inotify_watches(&wt, gd.as_deref(), cd.as_deref())
            })
            .await
            .map_err(|_| unsupported())??,
        );
        setup_cleanup.armed = false;
        let slot = setup_cleanup.slot.take();
        let guard = setup_cleanup.guard.take();
        Ok(Arc::new(AdoptWorkspaceFenceGuard {
            key,
            _slot: slot,
            _guard: guard,
            active: AtomicBool::new(true),
            tripped: AtomicBool::new(false),
            inotify_fd,
        }))
    }
}

/// Acquires the exclusive per-worktree [`AdoptWorkspaceFenceGuard`] keyed by canonical worktree `(dev, ino)`.
pub async fn acquire_adopt_workspace_fence(
    worktree: &std::path::Path,
) -> Result<std::sync::Arc<AdoptWorkspaceFenceGuard>, crate::error::Rejection> {
    acquire_adopt_workspace_fence_with_git(worktree, None, None).await
}

/// Waits deterministically until at least one caller is queued behind the held fence on `worktree`.
pub async fn wait_for_adopt_fence_waiter(
    worktree: &std::path::Path,
) -> Result<(), crate::error::Rejection> {
    use std::sync::atomic::Ordering;
    let canon = std::fs::canonicalize(worktree).map_err(|_| unsupported())?;
    let key = worktree_lock_key(&canon)?;
    let slot = {
        let map = adopt_worktree_fences().lock();
        map.get(&key)
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(unsupported)?
    };
    loop {
        let notified = slot.waiter_notify.notified();
        if slot.waiters.load(Ordering::Acquire) > 0 {
            return Ok(());
        }
        notified.await;
    }
}

/// Returns whether an active fence slot is currently registered for `worktree` (for leak verification).
pub fn adopt_fence_slot_present(worktree: &std::path::Path) -> bool {
    let Ok(canon) = std::fs::canonicalize(worktree) else {
        return false;
    };
    let Ok(key) = worktree_lock_key(&canon) else {
        return false;
    };
    adopt_worktree_fences().lock().contains_key(&key)
}
