use std::collections::BTreeMap;
#[cfg(unix)]
use std::fs::OpenOptions;
use std::io;
#[cfg(unix)]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::process;

const FLOCK_IDENTITY_PREFIX: &str = "flock:v1:";
#[cfg(unix)]
const FLOCK_LOCK_PREFIX: &str = "akort-daemon-";
#[cfg(unix)]
const FLOCK_LOCK_SUFFIX: &str = ".lock";

/// One daemon process, verifiable later: its pid and a native start identity (procfs boot id + start ticks, or a kernel-locked file when procfs is unavailable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonInstance {
    pub pid: u32,
    pub start_identity: String,
}

impl DaemonInstance {
    pub fn of(pid: u32) -> Option<Self> {
        Some(Self {
            pid,
            start_identity: process::ProcfsHost::start_identity(pid)?,
        })
    }

    /// Mints a kernel-lock-backed verifiable identity inside a private (`0o700`, owner-verified) directory when procfs
    /// is unavailable. Fails closed on non-Unix platforms where `unsafe`-free original-file identity verification is unavailable.
    /// The caller must retain the returned `File` for the lifetime of the process (or drop it in tests to model exit).
    pub fn new_flock_in(dir: &Path) -> io::Result<(Self, std::fs::File)> {
        #[cfg(not(unix))]
        {
            let _ = dir;
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "verifiable flock file identity requires Unix inode verification",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::OpenOptionsExt;

            ensure_private_dir(dir)?;
            let canonical_dir = std::fs::canonicalize(dir)?;
            verify_private_dir(&canonical_dir)?;
            let pid = std::process::id();
            let path = canonical_dir.join(format!(
                "{FLOCK_LOCK_PREFIX}{pid}-{}{FLOCK_LOCK_SUFFIX}",
                uuid::Uuid::now_v7()
            ));
            let mut opts = OpenOptions::new();
            opts.read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
            let file = opts.open(&path)?;
            file.try_lock().map_err(|err| match err {
                std::fs::TryLockError::WouldBlock => {
                    io::Error::new(io::ErrorKind::WouldBlock, "daemon instance lock contested")
                }
                std::fs::TryLockError::Error(error) => error,
            })?;
            let (dev, ino) = file_identity(&file)?;
            let encoded_path = hex::encode(path.as_os_str().as_bytes());
            Ok((
                Self {
                    pid,
                    start_identity: format!("{FLOCK_IDENTITY_PREFIX}{dev}:{ino}:{encoded_path}"),
                },
                file,
            ))
        }
    }

    /// Mints (or reuses) a process-lifetime `flock:v1:` identity inside `dir`. The lock `File` is retained in a
    /// process-wide static so dropping a `Hibernator` or store handle never unlocks it while this OS process is alive.
    pub fn process_flock_in(dir: &Path) -> io::Result<Self> {
        static PROCESS_FLOCKS: OnceLock<
            parking_lot::Mutex<BTreeMap<PathBuf, (DaemonInstance, std::fs::File)>>,
        > = OnceLock::new();
        ensure_private_dir(dir)?;
        let canonical_dir = std::fs::canonicalize(dir)?;
        verify_private_dir(&canonical_dir)?;
        let map = PROCESS_FLOCKS.get_or_init(|| parking_lot::Mutex::new(BTreeMap::new()));
        let mut guard = map.lock();
        if let Some((instance, _)) = guard.get(&canonical_dir) {
            return Ok(instance.clone());
        }
        let (instance, lease) = Self::new_flock_in(&canonical_dir)?;
        guard.insert(canonical_dir, (instance.clone(), lease));
        Ok(instance)
    }

    pub fn current() -> Option<Self> {
        static CURRENT: OnceLock<Option<DaemonInstance>> = OnceLock::new();
        CURRENT
            .get_or_init(|| {
                if let Some(procfs) = Self::of(std::process::id()) {
                    return Some(procfs);
                }
                let dir = default_flock_dir()?;
                Self::process_flock_in(&dir).ok()
            })
            .clone()
    }

    pub fn parse(encoded: &str) -> Option<Self> {
        let (pid, start_identity) = encoded.split_once('@')?;
        if start_identity.is_empty() {
            return None;
        }
        Some(Self {
            pid: pid.parse().ok()?,
            start_identity: start_identity.to_owned(),
        })
    }

    pub fn encode(&self) -> String {
        format!("{}@{}", self.pid, self.start_identity)
    }

    /// True when `encoded` is a legacy bare-UUID stamp minted before verifiable process identities existed.
    pub fn is_legacy_uuid(encoded: &str) -> bool {
        Self::parse(encoded).is_none() && uuid::Uuid::parse_str(encoded).is_ok()
    }

    /// Only an exited pid, a reused pid, another boot, or a kernel-released flock on the verified original file proves the process gone; anything unreadable is alive.
    pub fn verifiably_gone(&self, host: &dyn process::ProcessHost) -> bool {
        if let Some(rest) = self.start_identity.strip_prefix(FLOCK_IDENTITY_PREFIX) {
            return flock_verifiably_gone(rest);
        }
        matches!(
            host.inspect(self.pid, &self.start_identity),
            process::Liveness::Exited | process::Liveness::Reused
        )
    }
}

fn default_flock_dir() -> Option<PathBuf> {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(runtime).join("akort-daemon-instances"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(home).join(".akort").join("run"));
    }
    #[cfg(unix)]
    {
        let uid = rustix::process::geteuid().as_raw();
        Some(std::env::temp_dir().join(format!("akort-daemon-instances-{uid}")))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if std::fs::symlink_metadata(dir).is_err() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(dir)?;
        }
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.file_type().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "daemon instance directory must not be a symlink or non-directory",
            ));
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        verify_private_dir(dir)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "private Unix directory verification unavailable on this platform",
        ))
    }
}

fn verify_private_dir(dir: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "daemon instance directory is not a real directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = rustix::process::geteuid().as_raw();
        if meta.uid() != euid || (meta.mode() & 0o077) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "daemon instance directory must be owned by current user with 0700 permissions",
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "private Unix directory verification unavailable on this platform",
        ))
    }
}

#[cfg(unix)]
fn file_identity(file: &std::fs::File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(unix)]
fn parse_flock_stamp(rest: &str) -> Option<(u64, u64, PathBuf)> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let (dev_raw, rest) = rest.split_once(':')?;
    let (ino_raw, encoded_path) = rest.split_once(':')?;
    let dev = dev_raw.parse::<u64>().ok()?;
    let ino = ino_raw.parse::<u64>().ok()?;
    let bytes = hex::decode(encoded_path).ok()?;
    if bytes.is_empty() || bytes.contains(&0) {
        return None;
    }
    let path = PathBuf::from(OsStr::from_bytes(&bytes));
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return None;
    }
    let name = path.file_name()?.as_bytes();
    (name.starts_with(FLOCK_LOCK_PREFIX.as_bytes()) && name.ends_with(FLOCK_LOCK_SUFFIX.as_bytes()))
        .then_some((dev, ino, path))
}

/// Opens an existing lock file without following symlinks inside a verified private directory, checks its exact
/// original file identity (`dev`/`ino`/owner on Unix), and only then treats an acquired kernel lock as exit proof.
/// Fails closed unconditionally on non-Unix platforms.
#[cfg(unix)]
fn flock_verifiably_gone(rest: &str) -> bool {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let Some((expected_dev, expected_ino, path)) = parse_flock_stamp(rest) else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    if verify_private_dir(parent).is_err() {
        return false;
    }
    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    let Ok(file) = opts.open(&path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let euid = rustix::process::geteuid().as_raw();
    if meta.uid() != euid || meta.dev() != expected_dev || meta.ino() != expected_ino {
        return false;
    }
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            true
        }
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn flock_verifiably_gone(_rest: &str) -> bool {
    false
}

/// Whether `encoded` names a daemon process verifiably gone; an unparseable (pre-upgrade) instance never is.
pub fn instance_gone(encoded: &str, host: &dyn process::ProcessHost) -> bool {
    DaemonInstance::parse(encoded).is_some_and(|instance| instance.verifiably_gone(host))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn flock_identity_is_alive_while_leased_and_verifiably_gone_after_drop() {
        let dir = std::env::temp_dir().join(format!("akort-flock-inst-{}", uuid::Uuid::now_v7()));
        let (instance, lease) = DaemonInstance::new_flock_in(&dir).expect("mint flock instance");
        let encoded = instance.encode();
        assert_eq!(DaemonInstance::parse(&encoded), Some(instance.clone()));
        assert!(!DaemonInstance::is_legacy_uuid(&encoded));
        assert!(
            !instance_gone(&encoded, &process::ProcfsHost),
            "held flock lease proves daemon alive even within the same process"
        );
        drop(lease);
        assert!(
            instance_gone(&encoded, &process::ProcfsHost),
            "dropping the flock lease proves the owning process exited"
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !instance_gone(&encoded, &process::ProcfsHost),
            "missing lock file fails closed as unproven"
        );
    }

    #[cfg(unix)]
    #[test]
    fn process_flock_stays_alive_across_caller_drops_and_preserves_non_utf8_paths() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let base = std::env::temp_dir().join(format!("akort-nonutf8-{}", uuid::Uuid::now_v7()));
        let dir = base.join(OsStr::from_bytes(b"dir-\xff-raw"));
        let inst1 = DaemonInstance::process_flock_in(&dir).expect("mint process flock");
        let inst2 = DaemonInstance::process_flock_in(&dir).expect("reuse process flock");
        assert_eq!(inst1, inst2);
        let encoded = inst1.encode();
        assert!(
            !instance_gone(&encoded, &process::ProcfsHost),
            "process-lifetime flock remains alive even after callers drop"
        );

        let (ephemeral, lease) =
            DaemonInstance::new_flock_in(&dir).expect("mint non-utf8 flock instance");
        let ephemeral_enc = ephemeral.encode();
        assert!(!instance_gone(&ephemeral_enc, &process::ProcfsHost));
        drop(lease);
        assert!(
            instance_gone(&ephemeral_enc, &process::ProcfsHost),
            "non-UTF-8 Unix path bytes round-trip losslessly and verify after exit"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn replacement_file_symlink_or_world_writable_dir_never_proves_exit() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = std::env::temp_dir().join(format!("akort-flock-swap-{}", uuid::Uuid::now_v7()));
        let (instance, _lease) = DaemonInstance::new_flock_in(&dir).expect("mint flock instance");
        let encoded = instance.encode();
        let (_, _, lock_path) = parse_flock_stamp(
            instance
                .start_identity
                .strip_prefix(FLOCK_IDENTITY_PREFIX)
                .expect("flock prefix"),
        )
        .expect("parse stamp");

        // 1. Unlinking and replacing with a fresh unlocked file at the same pathname must fail closed (inode mismatch).
        std::fs::remove_file(&lock_path).expect("unlink original");
        std::fs::write(&lock_path, b"replacement").expect("create replacement file");
        assert!(
            !instance_gone(&encoded, &process::ProcfsHost),
            "an unlocked replacement file at the same pathname must NEVER prove exit"
        );

        // 2. Replacing with a symlink to an unlocked file must fail closed (O_NOFOLLOW + inode mismatch).
        let target = dir.join("decoy.lock");
        std::fs::write(&target, b"decoy").expect("create decoy");
        std::fs::remove_file(&lock_path).expect("unlink replacement");
        symlink(&target, &lock_path).expect("create symlink");
        assert!(
            !instance_gone(&encoded, &process::ProcfsHost),
            "a symlink at the lock pathname must NEVER prove exit"
        );

        // 3. Widening permissions on the directory fails closed even after lease drop.
        let dir2 = std::env::temp_dir().join(format!("akort-flock-perm-{}", uuid::Uuid::now_v7()));
        let (inst2, lease2) = DaemonInstance::new_flock_in(&dir2).expect("mint flock 2");
        let enc2 = inst2.encode();
        drop(lease2);
        std::fs::set_permissions(&dir2, std::fs::Permissions::from_mode(0o777))
            .expect("widen perms");
        assert!(
            !instance_gone(&enc2, &process::ProcfsHost),
            "a non-private (world-writable) directory must fail closed"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn legacy_uuid_classification_and_invalid_flock_paths_fail_closed() {
        let legacy = uuid::Uuid::now_v7().to_string();
        assert!(DaemonInstance::is_legacy_uuid(&legacy));
        assert!(!instance_gone(&legacy, &process::ProcfsHost));

        let traversal = format!("123@flock:v1:1:1:{}", hex::encode("/tmp/../etc/passwd"));
        assert!(!instance_gone(&traversal, &process::ProcfsHost));
    }
}
