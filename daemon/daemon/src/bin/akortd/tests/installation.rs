//! Boot steps 1 to 4: entering the install folder and comparing images.

use akort_daemon_updater::updater::activate::{DAEMON_BINARY_NAME, InstallFence};

use super::*;

const OWN_ID: &str = "1.0.0 abc";

struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An install folder whose akortd answers `--image-id` with `id`.
fn installed_image(label: &str, id: &str) -> (Folder, PathBuf) {
    let folder = Folder(temp_state_dir(label));
    std::fs::create_dir_all(&folder.0).expect("install folder");
    let path = folder.0.join(DAEMON_BINARY_NAME);
    let script = format!("#!/bin/sh\n[ \"$1\" = {IMAGE_ID_ARG} ] && echo '{id}'\n");
    // Written by a shell: a file open for writing here could leak into a concurrent fork and fail with ETXTBSY.
    let written = std::process::Command::new("sh")
        .args(["-c", "printf '%s' \"$2\" >\"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(&path)
        .arg(script)
        .status()
        .expect("run sh");
    assert!(written.success());
    (folder, path)
}

fn update_is_free(path: &std::path::Path) -> bool {
    let other = InstallFence::for_binary(path).expect("fence");
    other.begin_update().is_ok()
}

#[test]
fn the_installed_image_keeps_its_folder_until_the_fence_drops() {
    let (_folder, path) = installed_image("image-same", OWN_ID);
    let entered = enter_installation(path.clone(), OWN_ID, Some(OsStr::new("3")));
    let Ok(InstallStart::Continue(installed)) = entered else {
        panic!("the same image continues");
    };
    assert_eq!(installed.path, path);
    assert!(installed.fence.holds_in_use());
    assert!(!update_is_free(&path), "another akortd cannot update now");
    drop(installed);
    assert!(update_is_free(&path));
}

#[test]
fn a_replaced_image_is_reexecuted_with_the_folder_released() {
    let (_folder, path) = installed_image("image-new", "2.0.0 def");
    for (received, next) in [(None, 1), (Some("2"), 3)] {
        let entered = enter_installation(path.clone(), OWN_ID, received.map(OsStr::new));
        let Ok(InstallStart::Reexecute { count }) = entered else {
            panic!("another image is installed");
        };
        assert_eq!(count, next);
        assert!(update_is_free(&path), "the successor can enter the folder");
    }
    let gave_up = enter_installation(path.clone(), OWN_ID, Some(OsStr::new("3")));
    assert!(gave_up.is_err(), "the third re-execution was the last");
    assert!(update_is_free(&path));
}
