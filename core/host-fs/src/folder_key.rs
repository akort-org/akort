// SPDX-License-Identifier: AGPL-3.0-only

//! One name for a folder, whatever path reaches it.

use std::io;
use std::path::Path;
#[cfg(any(target_os = "linux", windows))]
use std::time::{SystemTime, UNIX_EPOCH};

/// The identity of the folder at `path`, which survives a restart; `None` if the system gives nothing that does.
pub fn folder_key(path: &Path) -> io::Result<Option<String>> {
    platform_key(path)
}

#[cfg(target_os = "linux")]
fn platform_key(path: &Path) -> io::Result<Option<String>> {
    use std::os::unix::fs::MetadataExt as _;

    let folder = std::fs::File::open(path)?;
    if !has_lasting_id(&folder)? {
        return Ok(None);
    }
    let file_system = rustix::fs::fstatvfs(&folder)?.f_fsid;
    let metadata = folder.metadata()?;
    Ok(key(
        "linux",
        file_system,
        metadata.ino(),
        metadata.created().ok(),
    ))
}

/// Whether `f_fsid` is the UUID, on btrfs mixed with the subvolume id; `st_dev` there, and `f_fsid` on XFS, may change at a mount.
#[cfg(target_os = "linux")]
fn has_lasting_id(folder: &std::fs::File) -> io::Result<bool> {
    // The magic numbers of btrfs, ext2 to ext4, and tmpfs, whose folders do not outlive its random UUID.
    Ok(matches!(
        rustix::fs::fstatfs(folder)?.f_type,
        0x9123_683E | 0xEF53 | 0x0102_1994
    ))
}

#[cfg(windows)]
fn platform_key(path: &Path) -> io::Result<Option<String>> {
    let folder = winapi_util::Handle::from_path_any(path)?;
    let info = winapi_util::file::information(&folder)?;
    Ok(key(
        "windows",
        info.volume_serial_number(),
        info.file_index(),
        folder.as_file().metadata()?.created().ok(),
    ))
}

// The ids macOS gives derive from the device number, which may change at a restart.
#[cfg(not(any(target_os = "linux", windows)))]
fn platform_key(path: &Path) -> io::Result<Option<String>> {
    std::fs::metadata(path).map(|_| None)
}

/// The creation time tells a folder from a later one that got the same file number. An id of 0 or `u64::MAX` is none.
#[cfg(any(target_os = "linux", windows))]
fn key(system: &str, file_system: u64, file: u64, created: Option<SystemTime>) -> Option<String> {
    let created = created?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    (file_system != 0 && file != 0 && file != u64::MAX && created != 0)
        .then(|| format!("{system}:{file_system:x}:{file:x}:{created:x}"))
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let name = format!("akort-folder-key-{}", uuid::Uuid::now_v7());
            let path = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn folder(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir(&path).expect("folder");
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn key_of(path: &Path) -> String {
        folder_key(path).expect("read").expect("an identity")
    }

    #[test]
    fn a_folder_keeps_its_key_and_shares_it_with_no_other() {
        let dir = TempDir::new();
        let (one, two) = (dir.folder("one"), dir.folder("two"));
        let before = key_of(&one);
        std::fs::write(one.join("file"), b"x").expect("write");
        assert_eq!(key_of(&one), before);
        assert_ne!(key_of(&two), before);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_link_has_the_key_of_its_folder() {
        let dir = TempDir::new();
        let one = dir.folder("one");
        let link = dir.0.join("link");
        std::os::unix::fs::symlink(&one, &link).expect("link");
        assert_eq!(key_of(&link), key_of(&one));
    }

    #[test]
    fn a_missing_folder_is_an_error_not_a_missing_key() {
        let dir = TempDir::new();
        let missing = folder_key(&dir.0.join("gone")).expect_err("missing");
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn two_folders_are_compared_while_both_are_open() {
        use crate::worktree::{FolderAt, folder_at};

        let dir = TempDir::new();
        let (one, two) = (dir.folder("one"), dir.folder("two"));
        let base = std::fs::canonicalize(&dir.0).expect("canonical");
        let base = base.to_str().expect("utf8");
        let base = PathBuf::from(akort_proto::strip_windows_verbatim_drive(base));
        let at = |name: &str| folder_at(&base.join(name), &base.join("one")).expect("folder");
        assert_eq!(at("one"), FolderAt::Same);
        assert_eq!(at("two"), FolderAt::Another);
        assert_eq!(at("gone"), FolderAt::Gone);
        std::fs::write(two.join("file"), b"x").expect("write");
        assert_eq!(at("two/file"), FolderAt::Another);
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{CWD, Mode, mkfifoat};

            std::os::unix::fs::symlink(&one, dir.0.join("link")).expect("link");
            assert_eq!(at("link"), FolderAt::Another);
            mkfifoat(CWD, dir.0.join("fifo"), Mode::RWXU).expect("fifo");
            assert_eq!(at("fifo"), FolderAt::Another, "and it does not block");
            let unreadable = at(&"x".repeat(300));
            assert!(
                matches!(unreadable, FolderAt::Unreadable(_)),
                "{unreadable:?}"
            );
        }
        std::fs::remove_dir(&one).expect("delete");
        assert!(folder_at(&base.join("two"), &base.join("one")).is_err());
    }

    #[test]
    fn a_reused_file_number_with_another_creation_time_is_another_folder() {
        let created = |nanos| Some(UNIX_EPOCH + Duration::from_nanos(nanos));
        let first = key("linux", 0xab, 0x10, created(0x20));
        assert_eq!(first.as_deref(), Some("linux:ab:10:20"));
        assert_ne!(key("linux", 0xab, 0x10, created(0x21)), first);
    }

    #[test]
    fn an_id_the_system_does_not_have_makes_no_key() {
        let created = Some(UNIX_EPOCH + Duration::from_secs(1));
        for (file_system, file) in [(0, 7), (7, 0), (7, u64::MAX)] {
            assert_eq!(key("linux", file_system, file, created), None);
        }
        assert_eq!(key("linux", 7, 7, None), None);
        assert_eq!(key("linux", 7, 7, Some(UNIX_EPOCH)), None);
    }
}
