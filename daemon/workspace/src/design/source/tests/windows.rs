// SPDX-License-Identifier: AGPL-3.0-only
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};

use akort_design::fs::WorkspaceFs;

use super::super::windows::{open_pinned_dir, open_root_chain, to_verbatim, verbatim_child};
use super::super::{RootedFs, SourceError, Step};
use super::MAX;
use super::support::{TempDir, assert_refused, once_at, open, write};

const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;

fn junction(link: &Path, target: &Path) {
    let status = std::process::Command::new("cmd")
        .raw_arg(format!(
            "/C mklink /J \"{}\" \"{}\"",
            link.display(),
            target.display()
        ))
        .stdout(std::process::Stdio::null())
        .status()
        .expect("run mklink");
    assert!(status.success(), "mklink /J {}", link.display());
}

fn assert_root_refused(root: &Path, expected: &SourceError) {
    let display = root.display().to_string();
    assert_refused(RootedFs::open(root), expected, &display);
}

#[test]
fn a_verbatim_root_reads_like_a_plain_one() {
    let root = TempDir::new("win-read");
    write(root.path(), "a/login.akd", b"nested");
    let verbatim = std::fs::canonicalize(root.path()).expect("canonical root");
    for root in [root.path(), verbatim.as_path()] {
        let fs = open(root);
        assert_eq!(fs.read_bytes("a/login.akd", MAX).unwrap(), b"nested");
        assert!(fs.exists("a/login.akd").unwrap());
        assert_eq!(fs.list_dir("a").unwrap()[0].rel_path, "a/login.akd");
    }
}

#[test]
fn junctions_anywhere_are_refused() {
    let temp = TempDir::new("win-junction");
    let real = TempDir::new("win-junction-real");
    write(real.path(), "login.akd", b"secret");
    write(real.path(), "sub/login.akd", b"secret");

    let root_link = temp.path().join("root-link");
    junction(&root_link, real.path());
    assert_root_refused(&root_link, &SourceError::Symlink);
    assert_root_refused(&root_link.join("sub"), &SourceError::Symlink);

    let root = temp.path().join("root");
    std::fs::create_dir_all(&root).expect("root");
    junction(&root.join("mid"), real.path());
    junction(&root.join("leaf.akd"), &real.path().join("sub"));
    let fs = open(&root);
    for path in ["mid/login.akd", "leaf.akd"] {
        assert_refused(fs.read_bytes(path, MAX), &SourceError::Symlink, path);
        assert_refused(fs.exists(path), &SourceError::Symlink, path);
    }
    assert_refused(fs.list_dir("mid"), &SourceError::Symlink, "mid");
    let error = super::support::refusal(fs.list_dir(""));
    assert!(
        error
            .to_string()
            .contains(&SourceError::Symlink.to_string()),
        "{error}"
    );
}

#[test]
fn a_file_symlink_is_refused() {
    let root = TempDir::new("win-symlink");
    let outside = TempDir::new("win-symlink-outside");
    write(outside.path(), "secret.akd", b"secret");
    let link = root.path().join("login.akd");
    match std::os::windows::fs::symlink_file(outside.path().join("secret.akd"), &link) {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) => {
            eprintln!("skipping: creating file symlinks needs SeCreateSymbolicLinkPrivilege");
            return;
        }
        Err(error) => panic!("symlink_file: {error}"),
    }
    let fs = open(root.path());
    let path = "login.akd";
    assert_refused(fs.read_bytes(path, MAX), &SourceError::Symlink, path);
    assert_refused(fs.exists(path), &SourceError::Symlink, path);
    assert_refused(fs.list_dir(""), &SourceError::Symlink, path);
}

fn spelled(path: &str) -> Result<String, SourceError> {
    let (root, names) = to_verbatim(Path::new(path))?;
    let joined = names.iter().fold(PathBuf::from(root), |parent, name| {
        verbatim_child(&parent, name)
    });
    Ok(joined.into_os_string().into_string().expect("utf-8"))
}

#[test]
fn the_walk_uses_one_verbatim_spelling() {
    for (input, expected) in [
        (r"C:\a\b.", r"\\?\C:\a\b."),
        (r"\\?\C:\a", r"\\?\C:\a"),
        (r"C:\", r"\\?\C:\"),
        (r"\\?\C:\", r"\\?\C:\"),
        (r"\\?\C:\a\\b\", r"\\?\C:\a\b"),
        (r"\\server\share\dir", r"\\?\UNC\server\share\dir"),
        (r"\\?\UNC\server\share\dir", r"\\?\UNC\server\share\dir"),
        (r"\\server\share", r"\\?\UNC\server\share\"),
        (r"\\server\share\", r"\\?\UNC\server\share\"),
        (r"\\?\UNC\server\share", r"\\?\UNC\server\share\"),
        (r"\\?\UNC\server\share\", r"\\?\UNC\server\share\"),
    ] {
        assert_eq!(spelled(input).as_deref(), Ok(expected), "{input}");
    }
    for (refused, error) in [
        (r"\\.\pipe\x", SourceError::Unsupported),
        (r"\\?\C:", SourceError::Unsupported),
        (r"C:a", SourceError::Unsupported),
        (r"\\?\UNC\server", SourceError::Unsupported),
        (r"\\?\UNC\", SourceError::Unsupported),
        (r"\\?\UNC\ser/ver\share", SourceError::Unsupported),
        (r"\\?\UNC\server\sh/are", SourceError::Unsupported),
        (r"\\?\C:\a/..\b", SourceError::BadSegment),
        (r"\\?\C:\a\.\b", SourceError::BadSegment),
        (r"\\?\C:\a\..\b", SourceError::Traversal),
        (r"C:\a\..\b", SourceError::Traversal),
        (r"\\?\GLOBALROOT\Device", SourceError::Unsupported),
    ] {
        assert_eq!(spelled(refused), Err(error), "{refused}");
    }
    assert_root_refused(Path::new(r"\\?\C:\a/..\b"), &SourceError::BadSegment);

    let root = TempDir::new("win-verbatim");
    let (opened, held) = open_root_chain(root.path()).expect("open chain");
    assert!(opened.as_os_str().to_string_lossy().starts_with(r"\\?\"));
    assert_eq!(
        std::fs::canonicalize(&opened).unwrap(),
        std::fs::canonicalize(root.path()).unwrap()
    );
    assert!(held.len() >= 2);
}

#[test]
fn held_folders_cannot_be_renamed_during_a_read() {
    for at in [Step::Folder(1), Step::FileOpened] {
        let root = TempDir::new("win-pinned");
        write(root.path(), "a/b/login.akd", b"original");
        let a = root.path().join("a");
        let renamed = root.path().join("a-moved");
        let (hook, ran) = once_at(at, {
            let (a, renamed) = (a.clone(), renamed.clone());
            move || {
                assert!(
                    std::fs::rename(&a, &renamed).is_err(),
                    "a held folder must not be renamable"
                );
            }
        });
        let fs = RootedFs::open_with_hook(root.path(), hook).expect("open root");
        let bytes = fs.read_bytes("a/b/login.akd", MAX);
        assert!(ran.get(), "rename hook must run");
        assert_eq!(bytes.expect("read stays on the pinned chain"), b"original");
        assert!(a.is_dir() && !renamed.exists());
    }
}

#[test]
fn the_root_cannot_be_replaced_from_open_until_drop() {
    let temp = TempDir::new("win-root");
    let root = temp.path().join("root");
    let moved = temp.path().join("moved");
    write(&root, "login.akd", b"original");
    let (hook, ran) = once_at(Step::RootOpened, {
        let (root, moved) = (root.clone(), moved.clone());
        move || assert!(std::fs::rename(&root, &moved).is_err(), "root is held")
    });
    let fs = RootedFs::open_with_hook(&root, hook).expect("open root");
    assert!(ran.get(), "rename hook must run");
    assert!(std::fs::rename(&root, &moved).is_err(), "root is held");
    assert_eq!(fs.read_bytes("login.akd", MAX).unwrap(), b"original");
    drop(fs);
    std::fs::rename(&root, &moved).expect("a released root is renamable");
}

#[test]
fn a_traverse_only_folder_handle_still_blocks_delete_and_rename() {
    let root = TempDir::new("win-traverse");
    let empty = root.path().join("empty");
    std::fs::create_dir(&empty).expect("empty dir");
    let held = open_pinned_dir(&empty).expect("pin with FILE_TRAVERSE | FILE_READ_ATTRIBUTES");
    assert!(
        std::fs::remove_dir(&empty).is_err(),
        "held dir must not be deletable"
    );
    assert!(
        std::fs::rename(&empty, root.path().join("moved")).is_err(),
        "held dir must not be renamable"
    );
    drop(held);
    std::fs::remove_dir(&empty).expect("released dir is deletable");
}

struct ResetAcl(PathBuf);

impl Drop for ResetAcl {
    fn drop(&mut self) {
        let _ = std::process::Command::new("icacls")
            .arg(&self.0)
            .arg("/reset")
            .output();
    }
}

fn icacls(path: &Path, args: &[&str]) {
    let output = std::process::Command::new("icacls")
        .arg(path)
        .args(args)
        .output()
        .expect("run icacls");
    assert!(output.status.success(), "icacls {args:?}: {output:?}");
}

#[test]
fn folders_with_a_traverse_only_acl_are_pinned_and_walked() {
    let temp = TempDir::new("win-traverse-acl");
    let sid = crate::ipc::current_user_sid().expect("current user sid");
    let traverse_only = format!("*{sid}:(X,RA,S)");

    let dir = temp.path().join("dir");
    std::fs::create_dir(&dir).expect("dir");
    {
        let _reset = ResetAcl(dir.clone());
        icacls(&dir, &["/inheritance:r", "/grant:r", &traverse_only]);
        assert!(
            std::fs::read_dir(&dir).is_err(),
            "negative control: dir is listable"
        );
        let held = open_pinned_dir(&dir).expect("pin a traverse-only dir");
        let removed = std::fs::remove_dir(&dir).expect_err("held dir was deleted");
        assert_eq!(
            removed.raw_os_error(),
            Some(ERROR_SHARING_VIOLATION),
            "{removed}"
        );
        let moved = temp.path().join("moved");
        let renamed = std::fs::rename(&dir, &moved).expect_err("held dir was renamed");
        assert_eq!(
            renamed.raw_os_error(),
            Some(ERROR_SHARING_VIOLATION),
            "{renamed}"
        );
        drop(held);
        std::fs::rename(&dir, &moved).expect("released dir is renamable");
        std::fs::remove_dir(&moved).expect("released dir is deletable");
    }

    let anc = temp.path().join("anc");
    let root = anc.join("root");
    write(&root, "login.akd", b"payload");
    icacls(&root, &["/grant", &format!("*{sid}:(OI)(CI)F")]);
    let _reset = ResetAcl(anc.clone());
    icacls(&anc, &["/inheritance:r", "/grant:r", &traverse_only]);
    assert!(
        std::fs::read_dir(&anc).is_err(),
        "negative control: anc is listable"
    );
    let bytes = open(&root).read_bytes("login.akd", MAX);
    assert_eq!(
        bytes.expect("read through a traverse-only ancestor"),
        b"payload"
    );
}

#[test]
fn device_and_global_roots_are_unsupported() {
    for root in [
        r"\\.\pipe\akort-test",
        r"\\?\GLOBALROOT\Device\HarddiskVolume1",
    ] {
        assert_root_refused(Path::new(root), &SourceError::Unsupported);
    }
}
