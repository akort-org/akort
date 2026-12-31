//! Boot step 3: comparing the running image with the installed one.

use std::ffi::OsStr;

use super::super::image::check_installed_image_within;
use super::*;

const LIMIT: Duration = Duration::from_secs(10);

/// An installed `akortd` that runs `body`; waits until no forked child still holds the script open for writing.
fn installed(root: &TempDir, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = root.0.join(DAEMON_BINARY_NAME);
    std::fs::write(
        &path,
        format!("#!/bin/sh\n[ \"$1\" = {IMAGE_ID_ARG} ] || exit 0\n{body}\n"),
    )
    .expect("script");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    for _ in 0..200 {
        match std::process::Command::new(&path).status() {
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(Duration::from_millis(10));
            }
            ran => {
                assert!(ran.expect("run").success());
                return path;
            }
        }
    }
    panic!("{} stayed busy", path.display());
}

#[test]
fn the_installed_image_decides_whether_this_process_continues() {
    let root = TempDir::new("image-compare");
    let path = installed(&root, "echo '2.0.0 abc'");
    let check = |own: &str, count: Option<&str>| {
        check_installed_image_within(&path, own, count.map(OsStr::new), LIMIT)
    };
    assert_eq!(
        check("2.0.0 abc", Some("3")).expect("same"),
        ImageCheck::Current
    );
    for (count, next) in [(None, 1), (Some("1"), 2), (Some("2"), 3)] {
        assert_eq!(
            check("1.0.0 abc", count).expect("differs"),
            ImageCheck::Reexecute { count: next }
        );
    }
    let error = check("1.0.0 abc", Some("3")).expect_err("gives up");
    assert!(
        error.to_string().contains(&path.display().to_string()),
        "{error}"
    );
    check("1.0.0 abc", Some("many")).expect_err("not a count");
}

#[test]
fn an_installed_file_without_an_id_is_refused_by_name() {
    let root = TempDir::new("image-silent");
    for (body, limit) in [
        ("exit 3", LIMIT),
        ("echo", LIMIT),
        ("exec sleep 30", Duration::from_millis(200)),
    ] {
        let path = installed(&root, body);
        let started = std::time::Instant::now();
        let error =
            check_installed_image_within(&path, "1.0.0 abc", None, limit).expect_err("no id");
        assert!(
            error.to_string().contains(&path.display().to_string()),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(20), "{body}");
        std::fs::remove_file(&path).expect("remove");
    }
}

#[test]
fn a_replaced_executable_resolves_to_its_install_path() {
    let root = TempDir::new("image-path");
    let path = root.0.join(DAEMON_BINARY_NAME);
    let deleted = PathBuf::from(format!("{} (deleted)", path.display()));
    assert_eq!(
        installed_path(deleted.clone()),
        deleted,
        "nothing is installed there"
    );
    std::fs::write(&path, b"new").expect("installed");
    assert_eq!(installed_path(deleted), path);
    assert_eq!(installed_path(path.clone()), path);
}

#[test]
fn this_image_names_its_version_and_commit() {
    let id = own_image_id();
    let (version, commit) = id.split_once(' ').expect("two parts");
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
    assert!(!commit.is_empty());
}
