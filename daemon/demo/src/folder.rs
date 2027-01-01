//! Which folders a demo host may fill: never one that holds an owner's data.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use akort_daemon_kernel::error::DaemonError;
use akort_daemon_kernel::ipc::write_private_file;
use akort_proto::strip_windows_verbatim_drive;

/// Marks a folder that a demo host has filled, so it may use it again.
const MARKER: &str = "akort-demo.marker";

/// Marks a new, empty or already marked folder as the host's own, and refuses every other. Only the returned path was checked.
pub(crate) fn claim(dir: &Path) -> Result<PathBuf, DaemonError> {
    claim_outside(dir, &owner_folders())
}

/// Where akortd and the desktop keep an owner's state by default.
fn owner_folders() -> Vec<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let under = |base: OsString| PathBuf::from(base).join("akort");
    let mut folders = vec![std::env::temp_dir().join("akort")];
    folders.extend(set("AKORT_STATE_DIR").map(PathBuf::from));
    folders.extend(set("LOCALAPPDATA").map(under));
    folders.extend(set("XDG_STATE_HOME").map(under));
    folders.extend(std::env::home_dir().map(|home| home.join(".local/state/akort")));
    folders
}

/// Refuses a folder in which not even a temporary one may be made.
pub(crate) fn refuse_owner_folder(dir: &Path) -> Result<(), DaemonError> {
    outside(dir, &owner_folders()).map(drop)
}

fn refused(dir: &Path, why: &str) -> DaemonError {
    DaemonError::Invalid(format!("the demo does not use {}: {why}", dir.display()))
}

/// The resolved path of `dir`, if it is not in one of the owner's folders.
fn outside(dir: &Path, owner_folders: &[PathBuf]) -> Result<PathBuf, DaemonError> {
    let real = resolve(dir)?;
    for owner in owner_folders {
        if real.starts_with(resolve(owner)?) {
            return Err(refused(dir, "it is the state folder of the real Akort"));
        }
    }
    Ok(real)
}

fn claim_outside(dir: &Path, owner_folders: &[PathBuf]) -> Result<PathBuf, DaemonError> {
    let real = outside(dir, owner_folders)?;
    if real.try_exists()? {
        let marker = real.join(MARKER).symlink_metadata();
        if marker.is_ok_and(|marker| marker.is_file()) {
            return Ok(real);
        }
        if std::fs::read_dir(&real)?.next().is_some() {
            return Err(refused(dir, "it holds files, but not the marker of a demo"));
        }
    }
    write_private_file(&real, MARKER, b"Filled by akort-demo; safe to delete.\n")?;
    Ok(real)
}

/// The path without symlinks, also if its last parts do not exist yet.
fn resolve(path: &Path) -> Result<PathBuf, DaemonError> {
    let path = std::path::absolute(path)?;
    if path.components().any(|part| part == Component::ParentDir) {
        let problem = format!("{} must not contain `..`", path.display());
        return Err(DaemonError::Invalid(problem));
    }
    for parent in path.ancestors() {
        // A dangling link is an entry too, and fails below instead of passing as a new folder.
        if parent.symlink_metadata().is_ok() {
            let missing = path.strip_prefix(parent).expect("its own ancestor");
            let real = parent.canonicalize()?.join(missing);
            let plain = real.to_str().map(strip_windows_verbatim_drive);
            return Ok(plain.map(PathBuf::from).unwrap_or(real));
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use akort_daemon_runtime::daemon::test_support::TempDir;

    use super::*;

    fn refusal(dir: &Path, owner: &Path) -> String {
        let claimed = claim_outside(dir, &[owner.to_owned()]);
        claimed.expect_err("refused").to_string()
    }

    #[test]
    fn a_new_an_empty_and_a_marked_folder_are_accepted() {
        let root = TempDir::new("demo-folder");
        let owner = root.0.join("owner");
        let (new, empty) = (root.0.join("new"), root.0.join("empty"));
        std::fs::create_dir(&empty).expect("an empty folder");
        for dir in [&new, &empty] {
            claim_outside(dir, std::slice::from_ref(&owner)).expect("accepted");
            std::fs::write(dir.join("state"), "demo").expect("fill it");
            claim_outside(dir, std::slice::from_ref(&owner)).expect("accepted again");
        }
    }

    #[test]
    fn a_folder_with_other_files_is_refused_and_left_alone() {
        let root = TempDir::new("demo-folder");
        let used = root.0.join("used");
        std::fs::create_dir(&used).expect("a folder");
        std::fs::write(used.join("akort.db"), "real").expect("fill it");
        let why = refusal(&used, &root.0.join("owner"));
        assert!(why.contains("not the marker"), "{why}");
        assert_eq!(std::fs::read_dir(&used).expect("list it").count(), 1);
    }

    #[test]
    fn the_owners_folder_is_refused_even_if_empty_or_missing() {
        let root = TempDir::new("demo-folder");
        let owner = root.0.join("state").join("akort");
        assert!(refusal(&owner, &owner).contains("the real Akort"));
        std::fs::create_dir_all(&owner).expect("an empty owner folder");
        for dir in [owner.clone(), owner.join("inside")] {
            assert!(refusal(&dir, &owner).contains("the real Akort"));
        }
        let listed = std::fs::read_dir(&owner).expect("list it").count();
        assert_eq!(listed, 0, "nothing was written");
    }

    #[cfg(unix)]
    #[test]
    fn the_owners_folder_is_refused_behind_a_symlink() {
        let root = TempDir::new("demo-folder");
        let state = root.0.join("state");
        let owner = state.join("akort");
        std::fs::create_dir(&state).expect("the parent");
        let parent = root.0.join("parent");
        std::os::unix::fs::symlink(&state, &parent).expect("link the parent");
        assert!(refusal(&parent.join("akort"), &owner).contains("the real Akort"));
        std::fs::create_dir(&owner).expect("an empty owner folder");
        let link = root.0.join("link");
        std::os::unix::fs::symlink(&owner, &link).expect("link the folder");
        assert!(refusal(&link, &owner).contains("the real Akort"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_switched_after_the_check_changes_nothing() {
        use crate::DemoHost;

        let root = TempDir::new("demo-folder");
        let (first, second) = (root.0.join("first"), root.0.join("second"));
        for dir in [&first, &second] {
            std::fs::create_dir(dir).expect("a folder");
        }
        let link = root.0.join("link");
        std::os::unix::fs::symlink(&first, &link).expect("link the first");
        let claimed = claim_outside(&link, &[root.0.join("owner")]).expect("accepted");
        std::fs::remove_file(&link).expect("remove the link");
        std::os::unix::fs::symlink(&second, &link).expect("link the second");

        let host = DemoHost::open(&claimed, "127.0.0.1:0".parse().unwrap()).expect("open");
        assert_eq!(host.daemon.state_dir(), first.canonicalize().unwrap());
        host.stop();
        assert!(first.join(MARKER).exists());
        let written = std::fs::read_dir(&second).expect("list it").count();
        assert_eq!(written, 0, "nothing was written");
        let host = DemoHost::open(&link, "127.0.0.1:0".parse().unwrap()).expect("open");
        assert_eq!(host.daemon.state_dir(), second.canonicalize().unwrap());
    }

    #[test]
    fn the_default_state_folder_is_an_owners_folder() {
        let home = std::env::home_dir().expect("a home folder");
        assert!(owner_folders().contains(&home.join(".local/state/akort")));
    }
}
