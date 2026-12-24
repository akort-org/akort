use std::fs::{File, TryLockError};
use std::io;
use std::ops::Deref;

/// An OS file lock unlocked explicitly on drop: a child forked by another thread dups the fd until its exec, so a mere close would keep the lock held.
#[derive(Debug)]
#[must_use = "dropping it releases the lock"]
pub struct HeldFileLock(File);

impl HeldFileLock {
    /// Waits for the exclusive lock.
    #[doc(hidden)]
    pub fn exclusive(file: File) -> io::Result<Self> {
        file.lock()?;
        Ok(Self(file))
    }

    /// Takes the exclusive lock if it is free; `Ok(Err(file))` hands the file back for a retry.
    #[doc(hidden)]
    pub fn try_exclusive(file: File) -> io::Result<Result<Self, File>> {
        let locked = file.try_lock();
        Self::settle(file, locked)
    }

    /// Takes a shared lock if no exclusive holder exists; `Ok(Err(file))` hands the file back.
    #[doc(hidden)]
    pub fn try_shared(file: File) -> io::Result<Result<Self, File>> {
        let locked = file.try_lock_shared();
        Self::settle(file, locked)
    }

    fn settle(file: File, locked: Result<(), TryLockError>) -> io::Result<Result<Self, File>> {
        match locked {
            Ok(()) => Ok(Ok(Self(file))),
            Err(TryLockError::WouldBlock) => Ok(Err(file)),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

impl Deref for HeldFileLock {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for HeldFileLock {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            tracing::warn!(%error, "explicit file unlock failed; the lock is released once every copy of its fd closes");
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    #[test]
    fn dropping_a_lock_releases_it_while_a_dup_of_its_fd_stays_open() {
        let path = std::env::temp_dir().join(format!("akort-file-lock-{}", uuid::Uuid::now_v7()));
        let open = || {
            File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .expect("open lock file")
        };
        for take in [HeldFileLock::try_exclusive, HeldFileLock::try_shared] {
            let held = take(open()).unwrap().expect("a free lock is taken");
            let dup = held.try_clone().expect("dup the fd as a fork does");
            assert!(HeldFileLock::try_exclusive(open()).unwrap().is_err());
            drop(held);
            let next = HeldFileLock::try_exclusive(open()).unwrap();
            assert!(next.is_ok(), "the dup does not keep a dropped lock held");
            drop((dup, next));
        }
        std::fs::remove_file(&path).expect("remove lock file");
    }
}
